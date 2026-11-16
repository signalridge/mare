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
                overrides.approval_policy = approvals.policy(approvals, nil)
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
                local safe = mare.config_redact(k, v, { sensitive = def and def.sensitive })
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
async fn llm_operation(conn: &Rc<Conn>, method: &str, mut arguments: J) -> std::result::Result<(), proto::RpcError> {
    if let Some((session, _)) = super::services::open_session(conn).await {
        arguments["session_id"] = J::String(session);
    }
    super::services::call(conn, "llm", method, arguments).await.map(|_| ())
}

/// Set an option backed by a service operation: `llm` through its contract (above), any other
/// service through its Lua operation.
async fn service_set(
    conn: &Rc<Conn>,
    host: &Host,
    service: &str,
    method: &str,
    value: J,
) -> std::result::Result<(), proto::RpcError> {
    if service == "llm" {
        let key = if method == "set_model" { "ref" } else { "effort" };
        return llm_operation(conn, method, json!({ key: value })).await;
    }
    call_service(host, service, method, vec![value]).await.map(|_| ()).map_err(super::failure)
}

pub(super) async fn options_set(
    conn: &Rc<Conn>,
    values: serde_json::Map<String, J>,
) -> std::result::Result<(), proto::RpcError> {
    let refuse = |code: i64, message: String| proto::RpcError { code, message, data: None };
    let host = &conn.host;
    // An option backed by a contract operation is that operation: the same authorization.
    for (key, operation) in [("model", "set_model"), ("effort", "set_effort")] {
        if values.contains_key(key) && !super::services::permits(conn, "llm", operation) {
            return Err(refuse(
                codes::INVALID_PARAMS,
                format!("option `{key}` needs `llm.{operation}` on this connection"),
            ));
        }
    }
    if !conn.primary {
        // SPEC 5.9 第零部分第 8 条: a peer may write only what the option declares grantable
        // (`peer = true`); model and effort are their `llm` operations, authorized above.
        let grantable: Function = host
            .lua()
            .load(
                r#"local key = ...
                local def = mare.options and mare.options[key:match("^[^.]+")]
                return def ~= nil and def.peer == true"#,
            )
            .set_name("=rpc/options.set peer")
            .into_function()
            .map_err(|e| refuse(codes::INTERNAL_ERROR, e.to_string()))?;
        for k in values.keys().filter(|k| !matches!(k.as_str(), "model" | "effort")) {
            let ok: bool = grantable.call(k.as_str()).map_err(|e| refuse(codes::INTERNAL_ERROR, e.to_string()))?;
            if !ok {
                return Err(refuse(
                    codes::INVALID_PARAMS,
                    format!("option `{k}` is not granted to peers; only the primary connection may modify it"),
                ));
            }
        }
    }
    let internal = super::failure;
    let invalid = |m: String| refuse(codes::INVALID_PARAMS, m);
    if values.contains_key("approval_constraints") {
        return Err(invalid("approval_constraints is read-only".into()));
    }
    // SPEC 5.8.2 第 6 条: the whole candidate is validated before anything is committed. The
    // registry options are checked here; model, effort and the approval policy are checked by
    // their own operation, and a later refusal rolls back what this call already committed.
    let generic: serde_json::Map<String, J> = values
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "model" | "effort" | "approval_policy"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let lua = host.lua();
    let problems: Vec<String> = {
        let f: Function = lua
            .load("return mare._validate_options(...)")
            .set_name("=rpc/options.set validate")
            .into_function()
            .map_err(|e| internal(e.into()))?;
        let t = json_to_lua(lua, &J::Object(generic.clone())).map_err(|e| internal(e.into()))?;
        f.call_async(t).await.map_err(|e| internal(e.into()))?
    };
    if !problems.is_empty() {
        return Err(invalid(problems.join("; ")));
    }
    let previous = read_options(host, Some(vec!["model".into(), "effort".into(), "approval_policy".into()]), false)
        .await
        .map_err(internal)?;
    let raw: Function = lua
        .load(
            r#"local op, k, v = ...
            if op == "get" then return mare._deepcopy(mare.config[k]) end
            if op == "restore" then
                mare.config[k] = v
                if mare._option_changed then mare._option_changed(k, v) end
                return
            end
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
        for (key, service, method) in
            [("model", "llm", "set_model"), ("effort", "llm", "set_effort"), ("approval_policy", "approvals", "set")]
        {
            if let Some(v) = values.get(key) {
                service_set(conn, host, service, method, v.clone()).await?;
                if let Some(old) = previous.get(key).filter(|old| !old.is_null()) {
                    done.push(Undo::Service(service, method, old.clone()));
                }
            }
        }
        for (k, v) in &generic {
            let old: Value = raw.call_async(("get", k.as_str())).await.map_err(|e| internal(e.into()))?;
            raw.call_async::<()>(("set", k.as_str(), json_to_lua(lua, v).map_err(|e| internal(e.into()))?))
                .await
                .map_err(|e| internal(e.into()))?;
            done.push(Undo::Option(k.clone(), old));
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        for undo in done.into_iter().rev() {
            let restored = match undo {
                Undo::Service(service, method, old) => {
                    service_set(conn, host, service, method, old).await.map_err(|e| anyhow::anyhow!(e.message))
                }
                Undo::Option(k, old) => raw.call_async::<()>(("restore", k, old)).await.map_err(Into::into),
            };
            if let Err(why) = restored {
                tracing::warn!("options.set rollback failed: {why}");
            }
        }
        return Err(e);
    }
    Ok(())
}
