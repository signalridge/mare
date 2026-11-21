//! `options.get` / `options.set` / `config.describe`: the effective config through `mare.o`
//! with shared sensitive-path redaction (matching `/config`).

use std::collections::BTreeMap;

use super::*;

async fn read_options(host: &Host, keys: Option<Vec<String>>, describe: bool) -> Result<J> {
    let lua = host.lua();
    let f: Function = lua
        .load(
            r#"
            local keys, describe, llm, approvals = ...
            local overrides = {}
            if approvals then
                overrides["plugins.approvals.policy"] = approvals.policy(approvals, nil)
                overrides.approval_constraints = {
                    policies = approvals.inheritance(approvals, nil),
                    review_all = approvals.review_required(approvals, nil),
                }
            end
            if llm then
                local m = llm.current(llm, nil)
                if m and m.ref ~= nil then overrides.model = m.ref end
                local eff = llm.raw_effort(llm, nil)
                if eff ~= nil then overrides.effort = eff end
            end
            if describe then
                return mare.config_describe(keys, { overrides = overrides })
            end
            local out = {}
            local function put(k, v)
                local def = mare.options and mare.options[k]
                local safe = mare.config_redact(k, v)
                if safe ~= nil then out[k] = safe end
            end
            if type(keys) == "table" and #keys > 0 then
                for _, k in ipairs(keys) do
                    local v = mare._resolve_config_key(k, overrides)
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
        .set_name("=rpc/options.get")
        .into_function()?;
    let keys_lua = match keys {
        Some(k) => json_to_lua(lua, &json!(k))?,
        None => Value::Nil,
    };
    let llm_val = host.service_table("llm").map(Value::Table).unwrap_or(Value::Nil);
    let approvals_val = host.service_table("approvals").map(Value::Table).unwrap_or(Value::Nil);
    let v: Value = f.call_async((keys_lua, describe, llm_val, approvals_val)).await?;
    Ok(lua_to_json(lua, v)?)
}

pub(super) async fn options_get(host: &Host, keys: Option<Vec<String>>, describe: bool) -> Result<J> {
    let raw = read_options(host, keys, describe).await?;
    if !describe {
        return Ok(raw);
    }
    let descriptors: BTreeMap<String, proto::OptionDescriptor> = serde_json::from_value(raw)?;
    Ok(serde_json::to_value(descriptors)?)
}

pub(super) async fn config_describe(host: &Host, keys: Option<Vec<String>>) -> Result<J> {
    let raw = read_options(host, keys, true).await?;
    let options: BTreeMap<String, proto::OptionDescriptor> = serde_json::from_value(raw)?;
    let lua = host.lua();
    let warnings_fn: Function = lua
        .load("return (mare.config_warnings and mare.config_warnings()) or {}")
        .set_name("=rpc/config.describe.warnings")
        .into_function()?;
    let warnings_val: Value = warnings_fn.call_async(()).await?;
    let warnings = match lua_to_json(lua, warnings_val)? {
        J::Array(items) => items.into_iter().filter_map(|v| v.as_str().map(mare_shared::redact::redact_str)).collect(),
        _ => vec![],
    };
    Ok(serde_json::to_value(proto::ConfigDescribeResult { options, warnings })?)
}

/// The model and effort options are the llm contract operations themselves: the same
/// authorization, session addressing and structured errors as `services.call`.
async fn llm_operation(
    conn: &Rc<Conn>,
    host: &Host,
    session_id: Option<&str>,
    method: &str,
    mut arguments: J,
) -> std::result::Result<(), proto::RpcError> {
    if let Some(sid) = session_id {
        arguments["session_id"] = J::String(sid.to_owned());
    } else if let Some((session, _)) = super::services::open_session(host).await {
        arguments["session_id"] = J::String(session);
    }
    super::services::call(conn, "llm", method, arguments).await.map(|_| ())
}

/// Set an option backed by a service operation: `llm` through its contract (above), any other
/// service through its Lua operation.
async fn service_set(
    conn: &Rc<Conn>,
    session_id: &str,
    host: &Host,
    service: &str,
    method: &str,
    value: J,
) -> std::result::Result<(), proto::RpcError> {
    if service == "llm" {
        let key = if method == "set_model" { "ref" } else { "effort" };
        return llm_operation(conn, host, Some(session_id), method, json!({ key: value })).await;
    }
    call_service(host, service, method, vec![value]).await.map(|_| ()).map_err(super::failure)
}

pub(super) async fn options_set(
    conn: &Rc<Conn>,
    rt: &Rc<SessionRuntime>,
    values: serde_json::Map<String, J>,
    sync_base: bool,
) -> std::result::Result<(), proto::RpcError> {
    let refuse = |code: proto::ErrorCode, message: String| proto::RpcError::core(code, message);
    let host = &rt.host;
    // An option backed by a contract operation is that operation: the same authorization. By
    // design (协调 2026-11-16, b12 #1) `model` and `effort` are not gated by `peer = true`: a peer
    // may set them exactly when it holds `llm.set_model` / `llm.set_effort`.
    for (key, operation) in [("model", "set_model"), ("effort", "set_effort")] {
        if values.contains_key(key) && !super::services::permits_on(conn, host, "llm", operation) {
            return Err(refuse(
                proto::ErrorCode::InvalidArguments,
                format!("option `{key}` needs `llm.{operation}` on this connection"),
            ));
        }
    }
    if !conn.is_owner() {
        // SPEC 5.9 第零部分第 8 条: a peer may write only what the option declares grantable
        // (`peer = true`); model and effort are their `llm` operations, authorized above.
        let grantable: Function = host
            .lua()
            .load(
                r#"local key = ...
                local plugin, option = key:match("^plugins%.([^.]+)%.([^.]+)")
                local def
                if plugin then
                    def = mare._plugin_schemas and mare._plugin_schemas[plugin] and mare._plugin_schemas[plugin][option]
                else
                    def = mare.options and mare.options[key:match("^[^.]+")]
                end
                return def ~= nil and def.peer == true"#,
            )
            .set_name("=rpc/options.set peer")
            .into_function()
            .map_err(|e| refuse(proto::ErrorCode::Internal, e.to_string()))?;
        for k in values.keys().filter(|k| !matches!(k.as_str(), "model" | "effort")) {
            let ok: bool = grantable.call(k.as_str()).map_err(|e| refuse(proto::ErrorCode::Internal, e.to_string()))?;
            if !ok {
                return Err(refuse(
                    proto::ErrorCode::InvalidArguments,
                    format!("option `{k}` is not granted to peers; only the primary connection may modify it"),
                ));
            }
        }
    }
    let internal = super::failure;
    // validation problems and an owner's refusal may quote values: redacted before they leave
    // (batch 7 §1.7)
    let invalid = |m: String| refuse(proto::ErrorCode::InvalidArguments, mare_shared::redact::redact_str(&m));
    if values.contains_key("approval_constraints") {
        return Err(invalid("approval_constraints is read-only".into()));
    }
    // SPEC 5.8.2 第 6 条: the whole candidate is validated before anything is committed. Model
    // and effort are checked by their own operation; a `plugins.<p>.<path>` key is that plugin's
    // option, written through `mare.plugin` (validated, applied and waited for by its owner). A
    // later refusal rolls back what this call already committed.
    let mut plugin_writes: BTreeMap<String, serde_json::Map<String, J>> = BTreeMap::new();
    let mut dotted: std::collections::BTreeSet<String> = Default::default();
    let mut generic = serde_json::Map::new();
    for (k, v) in &values {
        if matches!(k.as_str(), "model" | "effort") {
            continue;
        }
        // the root `plugins` table would replace every plugin's committed options and skip their
        // owners' apply: a plugin option is written as `plugins.<plugin>.<option>` (b52 CFG)
        if k == "plugins" {
            return Err(invalid(
                "set a plugin option as plugins.<plugin>.<option>, not the whole plugins table".into(),
            ));
        }
        let Some(rest) = k.strip_prefix("plugins.") else {
            generic.insert(k.clone(), v.clone());
            continue;
        };
        let mut parts = rest.split('.');
        let (Some(plugin), Some(first)) = (parts.next(), parts.next()) else {
            return Err(invalid(format!("option `{k}`: name a plugin option as plugins.<plugin>.<option>")));
        };
        // `plugins.p.a.b = v` is `{ a = { b = v } }`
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
    }
    let lua = host.lua();
    let problems: Vec<String> = {
        let f: Function = lua
            .load("return mare._validate_options(...)")
            .set_name("=rpc/options.set validate")
            .into_function()
            .map_err(|e| internal(e.into()))?;
        let mut all = generic.clone();
        if !plugin_writes.is_empty() {
            all.insert("plugins".into(), serde_json::to_value(&plugin_writes).map_err(|e| internal(e.into()))?);
        }
        let t = mare_shared::lua::json_to_lua_with_null(lua, &J::Object(all)).map_err(|e| internal(e.into()))?;
        f.call_async(t).await.map_err(|e| internal(e.into()))?
    };
    if !problems.is_empty() {
        return Err(invalid(problems.join("; ")));
    }
    let previous = read_options(host, Some(vec!["model".into(), "effort".into()]), false).await.map_err(internal)?;
    let raw: Function = lua
        .load(
            r#"local op, k, v = ...
            if op == "get" then return mare._deepcopy(mare.config[k]) end
            if op == "restore" then
                mare.config[k] = v
                if mare._option_changed then mare._option_changed(k, v) end
                return
            end
            if op == "plugins" then return mare._config_write(k, v) end
            local o = rawget(mare, "o")
            if o then o[k] = v else mare.config[k] = v end"#,
        )
        .set_name("=rpc/options.set")
        .into_function()
        .map_err(|e| internal(e.into()))?;
    // (what to undo) in commit order
    enum Undo {
        Service(&'static str, &'static str, J),
        Option(String, Value),
    }
    let mut done: Vec<Undo> = vec![];
    let result: std::result::Result<(), proto::RpcError> = async {
        // Model admission can compact or fail: it goes first, so nothing else is applied yet.
        for (key, service, method) in [("model", "llm", "set_model"), ("effort", "llm", "set_effort")] {
            if let Some(v) = values.get(key) {
                service_set(conn, &rt.session_id, host, service, method, v.clone()).await?;
                if let Some(old) = previous.get(key).filter(|old| !old.is_null()) {
                    done.push(Undo::Service(service, method, old.clone()));
                }
            }
        }
        for (k, v) in &generic {
            let old: Value = raw.call_async(("get", k.as_str())).await.map_err(|e| internal(e.into()))?;
            raw.call_async::<()>((
                "set",
                k.as_str(),
                mare_shared::lua::json_to_lua_with_null(lua, v).map_err(|e| internal(e.into()))?,
            ))
            .await
            .map_err(|e| internal(e.into()))?;
            done.push(Undo::Option(k.clone(), old));
        }
        // every `plugins.*` key of the batch is one transaction (config_txn.lua): validated,
        // committed, applied by each owner and announced — or refused with every plugin's
        // config, running cfg and live state restored (b35a CFG). It goes last, so nothing after
        // it needs undoing.
        if !plugin_writes.is_empty() {
            let batch = mare_shared::lua::json_to_lua_with_null(
                lua,
                &serde_json::to_value(&plugin_writes).map_err(|e| internal(e.into()))?,
            )
            .map_err(|e| internal(e.into()))?;
            let mut marks = serde_json::Map::new();
            for path in &dotted {
                let mut parts = path.splitn(3, '.').skip(1);
                if let (Some(p), Some(k)) = (parts.next(), parts.next()) {
                    let own = marks.entry(p.to_string()).or_insert_with(|| json!({}));
                    own[k] = json!(true);
                }
            }
            let marks = json_to_lua(lua, &J::Object(marks)).map_err(|e| internal(e.into()))?;
            raw.call_async::<()>(("plugins", batch, marks)).await.map_err(|e| invalid(e.to_string()))?;
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        for undo in done.into_iter().rev() {
            let restored = match undo {
                Undo::Service(service, method, old) => service_set(conn, &rt.session_id, host, service, method, old)
                    .await
                    .map_err(|e| anyhow::anyhow!("{}", e.message())),
                Undo::Option(k, old) => raw.call_async::<()>(("restore", k, old)).await.map_err(Into::into),
            };
            if let Err(why) = restored {
                tracing::warn!("options.set rollback failed: {why}");
            }
        }
        return Err(e);
    }
    if sync_base {
        {
            let mut defaults = conn.rpc.runtime_defaults.borrow_mut();
            if let Some(v) = values.get("model") {
                defaults.model = (!v.is_null()).then(|| v.clone());
            }
            if let Some(v) = values.get("effort") {
                defaults.effort = (!v.is_null()).then(|| v.clone());
            }
        }
        let mut base = conn.rpc.base_opts.borrow_mut();
        if !base.config.is_object() {
            base.config = json!({});
        }
        if let Some(root) = base.config.as_object_mut() {
            for (k, v) in &generic {
                apply_base_config_leaf(root, k, v.clone());
            }
            if !plugin_writes.is_empty() {
                if !root.get("plugins").is_some_and(J::is_object) {
                    root.insert("plugins".into(), json!({}));
                }
                if let Some(J::Object(plugins_root)) = root.get_mut("plugins") {
                    for (plugin, own) in plugin_writes {
                        apply_base_config_leaf(plugins_root, &plugin, J::Object(own));
                    }
                }
            }
        }
    }
    Ok(())
}

fn apply_base_config_leaf(into: &mut serde_json::Map<String, J>, key: &str, value: J) {
    match value {
        J::Null => {
            into.remove(key);
        }
        J::Object(more) => {
            if let Some(J::Object(existing)) = into.get_mut(key) {
                for (k, v) in more {
                    apply_base_config_leaf(existing, &k, v);
                }
            } else {
                let mut clean = serde_json::Map::new();
                for (k, v) in more {
                    apply_base_config_leaf(&mut clean, &k, v);
                }
                into.insert(key.to_string(), J::Object(clean));
            }
        }
        other => {
            into.insert(key.to_string(), other);
        }
    }
}

/// Put `value` at `key` in `into`, merging objects leaf by leaf: `a.b.x` and `a.b.y` in one
/// request both land.
fn merge_leaves(into: &mut serde_json::Map<String, J>, key: &str, value: J) {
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
