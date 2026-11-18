//! C16 only: bind the public script service to an RPC connection's lifetime.
use super::*;

/// `sandbox.method(...)` as the connection: its cells, runs and reset are the connection's, never
/// another connection's (a-step3 #1). A mare.Service is read through the connection's fiber
/// (`self.ctx` = the connection, as `terminal.*`); a plain-table provider gets the connection's
/// owner as its caller in the old Ctx shape (step 7/8).
pub(super) async fn owned_call(conn: &Rc<Conn>, method: &str, args: MultiValue) -> Result<MultiValue> {
    let kernel = &conn.host.kernel;
    let native = kernel.service("sandbox").is_some_and(|service| kernel.is_cordis_service(&service));
    if native {
        return Ok(super::tree_hooks::connection_call::<MultiValue>(conn, "sandbox", method, args).await?);
    }
    let caller = mare_kernel::legacy_ctx(kernel, conn.ctx_id)?;
    let proxy = kernel.service_proxy("sandbox", Value::UserData(caller))?;
    let Value::Table(proxy) = proxy else { anyhow::bail!("sandbox service is unavailable") };
    let function: Function = proxy.get(method)?;
    let mut arguments = MultiValue::new();
    arguments.push_back(Value::Table(proxy));
    arguments.extend(args);
    Ok(function.call_async::<MultiValue>(arguments).await?)
}

pub(super) async fn owned_json(conn: &Rc<Conn>, method: &str, args: Vec<J>) -> Result<J> {
    let lua = conn.host.lua();
    let args =
        args.iter().map(|v| mare_shared::lua::json_to_lua_lossless(lua, v)).collect::<mlua::Result<MultiValue>>()?;
    let value = owned_call(conn, method, args).await?.into_iter().next().unwrap_or(Value::Nil);
    Ok(if matches!(value, Value::Nil) { J::Null } else { mare_shared::lua::strict_lua_to_json(lua, value)? })
}

pub(super) async fn run(conn: &Rc<Conn>, params: proto::SandboxRunParams, start: bool) -> Result<J> {
    anyhow::ensure!(!params.id.is_empty() && params.id.len() <= 128, "sandbox id must contain 1..128 bytes");
    anyhow::ensure!(!conn.sandbox_runs.borrow().contains_key(&params.id), "sandbox id is already active");
    let lua = conn.host.lua();
    let token = mare_binding::task::Token(Default::default());
    conn.sandbox_runs.borrow_mut().insert(params.id.clone(), token.clone());
    struct Guard<'a>(&'a Conn, String, bool);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            if !self.2
                && let Some(token) = self.0.sandbox_runs.borrow_mut().remove(&self.1)
            {
                token.0.cancel();
            }
        }
    }
    let mut guard = Guard(conn, params.id.clone(), false);
    let opts = lua.create_table()?;
    opts.set("id", format!("rpc-{}/{}", conn.ctx_id, params.id))?;
    opts.set(
        "capabilities",
        mare_shared::lua::json_to_lua_lossless(lua, &serde_json::to_value(params.capabilities)?)?,
    )?;
    match params.timeout_ms {
        Some(proto::SandboxTimeout::Millis(ms)) => opts.set("timeout_ms", ms)?,
        Some(proto::SandboxTimeout::Disabled(())) => opts.set("timeout_ms", false)?,
        None => {}
    }
    opts.set("state_owner", format!("rpc-{}/{}", conn.ctx_id, params.state_owner.as_deref().unwrap_or("session")))?;
    opts.set("yield_time_ms", params.yield_time_ms)?;
    opts.set("max_output_tokens", params.max_output_tokens)?;
    opts.set("cancel", token)?;
    let result = owned_call(
        conn,
        if start { "start" } else { "run" },
        MultiValue::from_vec(vec![Value::String(lua.create_string(params.code)?), Value::Table(opts)]),
    )
    .await?;
    let value = result.into_iter().next().unwrap_or(Value::Nil);
    let result = mare_shared::lua::strict_lua_to_json(lua, value)?;
    if start {
        guard.2 = result.get("status").and_then(J::as_str) == Some("running");
        return cell_result(params.id, &result);
    }
    let result = proto::SandboxRunResult {
        id: params.id,
        result: result.get("result").cloned(),
        output: result.get("output").and_then(J::as_str).unwrap_or("").to_string(),
        output_items: result.get("output_items").and_then(J::as_array).cloned().unwrap_or_default(),
        error: result.get("error").and_then(J::as_str).map(str::to_string),
        is_error: result.get("is_error").and_then(J::as_bool).unwrap_or(false),
        cancelled: result.get("cancelled").and_then(J::as_bool).unwrap_or(false),
        stop_unconfirmed: result.get("stop_unconfirmed").and_then(J::as_bool),
    };
    Ok(serde_json::to_value(result)?)
}

fn cell_result(id: String, result: &J) -> Result<J> {
    Ok(serde_json::to_value(proto::SandboxCellResult {
        cell_id: id,
        status: result.get("status").and_then(J::as_str).unwrap_or("failed").to_string(),
        content: result.get("content").and_then(J::as_array).cloned().unwrap_or_default(),
        result: result.get("result").cloned(),
        error: result.get("error").and_then(J::as_str).map(str::to_string),
        is_error: result.get("is_error").and_then(J::as_bool).unwrap_or(false),
        cancelled: result.get("cancelled").and_then(J::as_bool).unwrap_or(false),
        stop_unconfirmed: result.get("stop_unconfirmed").and_then(J::as_bool),
    })?)
}

pub(super) async fn wait(conn: &Rc<Conn>, params: proto::SandboxWaitParams) -> Result<J> {
    if !conn.sandbox_runs.borrow().contains_key(&params.id) {
        return cell_result(
            params.id,
            &json!({"status":"missing","is_error":true,"error":"Script cell does not exist or belongs to another connection"}),
        );
    }
    let mut options = json!({"terminate":params.terminate});
    if let Some(value) = params.yield_time_ms {
        options["yield_time_ms"] = json!(value);
    }
    if let Some(value) = params.max_output_tokens {
        options["max_output_tokens"] = json!(value);
    }
    let value = owned_json(conn, "wait", vec![json!(format!("rpc-{}/{}", conn.ctx_id, params.id)), options]).await?;
    if value.get("status").and_then(J::as_str) != Some("running") {
        conn.sandbox_runs.borrow_mut().remove(&params.id);
    }
    cell_result(params.id, &value)
}
