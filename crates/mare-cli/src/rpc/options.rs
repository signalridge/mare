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
        for k in values.keys() {
            if super::access::is_owner_only_option(k) {
                return Err(refuse(
                    codes::INVALID_PARAMS,
                    format!("option `{k}` may only be modified by the primary connection"),
                ));
            }
        }
    }
    let internal = |e: anyhow::Error| refuse(codes::INTERNAL_ERROR, e.to_string());
    // Model admission can compact or fail. Do it before effort or other settings mutate so a
    // rejected model switch cannot leave half of the requested settings behind.
    if let Some(model) = values.get("model") {
        llm_operation(conn, "set_model", json!({ "ref": model })).await?;
    }
    for (k, v) in values {
        match k.as_str() {
            // model / effort go through the llm service (validation, state.json, events)
            "approval_constraints" => return Err(internal(anyhow::anyhow!("approval_constraints is read-only"))),
            "approval_policy" => {
                call_service(host, "approvals", "set", vec![v]).await.map_err(internal)?;
            }
            "model" => {}
            "effort" => {
                llm_operation(conn, "set_effort", json!({ "effort": v })).await?;
            }
            _ => {
                let lua = host.lua();
                let f: Function = lua
                    .load(
                        r#"local k, v = ...
                        local o = rawget(mare, "o")
                        if o then o[k] = v else mare.config[k] = v end"#,
                    )
                    .set_name("=rpc/options.set")
                    .into_function()
                    .map_err(|e| internal(e.into()))?;
                f.call_async::<()>((k, json_to_lua(lua, &v).map_err(|e| internal(e.into()))?))
                    .await
                    .map_err(|e| internal(e.into()))?;
            }
        }
    }
    Ok(())
}
