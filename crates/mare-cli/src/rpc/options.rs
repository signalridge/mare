//! `options.get` / `options.set`: the effective config through `mare.o`.

use super::*;

pub(super) async fn options_get(host: &Host, keys: Option<Vec<String>>) -> Result<J> {
    let lua = host.lua();
    let f: Function = lua
        .load(
            r#"
            local keys = ...
            local out = {}
            local o = rawget(mare, "o")
            local function get(k)
                if mare._rpc_approvals then
                    if k == "approval_policy" then return mare._rpc_approvals.policy(mare._rpc_approvals, nil) end
                    if k == "approval_constraints" then return {
                        policies = mare._rpc_approvals.inheritance(mare._rpc_approvals, nil),
                        review_all = mare._rpc_approvals.review_required(mare._rpc_approvals, nil),
                    } end
                end
                if o then
                    local ok, v = pcall(function() return o[k] end)
                    if ok and v ~= nil then return v end
                end
                return mare.config[k]
            end
            if keys then
                for _, k in ipairs(keys) do out[k] = get(k) end
            else
                for k, v in pairs(mare.config) do
                    if type(v) ~= "table" or k == "theme" or k == "keys" then out[k] = v end
                end
                if mare._rpc_approvals then
                    out.approval_policy = get("approval_policy")
                    out.approval_constraints = get("approval_constraints")
                end
                local llm = mare._rpc_llm
                if llm then
                    local m = llm:current()
                    out.model = m and m.ref or out.model
                    out.effort = llm:raw_effort()
                end
            end
            return out
        "#,
        )
        .set_name("=rpc/options.get")
        .into_function()?;
    let llm = host.service_table("llm");
    let mare: Table = lua.globals().get("mare")?;
    if let Some(l) = &llm {
        // a bound proxy-less helper: llm service methods take (impl, caller, ...)
        let wrapper = lua
            .load(
                r#"local impl = ...
                return { current = function() return impl.current(impl, nil) end,
                         raw_effort = function() return impl.raw_effort(impl, nil) end }"#,
            )
            .call::<Table>(l.clone())?;
        mare.raw_set("_rpc_llm", wrapper)?;
    }
    mare.raw_set("_rpc_approvals", host.service_table("approvals"))?;
    let keys = match keys {
        Some(k) => json_to_lua(lua, &json!(k))?,
        None => Value::Nil,
    };
    let v: Value = f.call_async(keys).await?;
    mare.raw_set("_rpc_llm", Value::Nil)?;
    mare.raw_set("_rpc_approvals", Value::Nil)?;
    Ok(lua_to_json(lua, v)?)
}

pub(super) async fn options_set(host: &Host, values: serde_json::Map<String, J>) -> Result<()> {
    // Model admission can compact or fail. Do it before effort or other settings mutate so a
    // rejected model switch cannot leave half of the requested settings behind.
    if let Some(model) = values.get("model") {
        call_service(host, "llm", "set_model", vec![model.clone()]).await?;
    }
    for (k, v) in values {
        match k.as_str() {
            // model / effort go through the llm service (validation, state.json, events)
            "approval_constraints" => anyhow::bail!("approval_constraints is read-only"),
            "approval_policy" => {
                call_service(host, "approvals", "set", vec![v]).await?;
            }
            "model" => {}
            "effort" => {
                call_service(host, "llm", "set_effort", vec![v]).await?;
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
                    .into_function()?;
                f.call_async::<()>((k, json_to_lua(lua, &v)?)).await?;
            }
        }
    }
    Ok(())
}
