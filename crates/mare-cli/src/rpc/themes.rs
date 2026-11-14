//! Theme-only declarative bridge. Registrations/layers belong to the connection context;
//! component previews use the existing JSON-safe Node description, never remote functions.
use super::*;

pub(super) async fn handle(conn: &Rc<Conn>, method: &str, params: &Option<J>) -> Result<J> {
    let action = method.strip_prefix("theme.").unwrap_or("");
    let host = &conn.host;
    let lua = host.lua();
    let service = host.service_table("theme").ok_or_else(|| anyhow::anyhow!("theme service unavailable"))?;
    let object = params.clone().unwrap_or_else(|| json!({}));
    // Validate the advertised wire contract before the Lua provider sees any mutation.
    match action {
        "list" | "get" | "inspect" | "cancel_preview" => {
            serde_json::from_value::<mare_protocol::EmptyParams>(object.clone())?;
        }
        "select" => {
            serde_json::from_value::<mare_protocol::ThemeSelectParams>(object.clone())?;
        }
        "preview" | "unregister" => {
            serde_json::from_value::<mare_protocol::ThemeNameParams>(object.clone())?;
        }
        "register" => {
            serde_json::from_value::<mare_protocol::ThemeRegisterParams>(object.clone())?;
        }
        "override" => {
            serde_json::from_value::<mare_protocol::ThemeOverrideParams>(object.clone())?;
        }
        "reset" => {
            serde_json::from_value::<mare_protocol::ThemeResetParams>(object.clone())?;
        }
        _ => anyhow::bail!("unknown theme method"),
    }
    let required = |key: &str| -> Result<J> {
        object.get(key).cloned().ok_or_else(|| anyhow::anyhow!("missing theme parameter: {key}"))
    };
    let mut args = MultiValue::new();
    args.push_back(Value::Table(service.clone()));
    args.push_back(Value::UserData(conn.ctx.clone()));
    let function = match action {
        "list" | "get" | "inspect" | "cancel_preview" => action,
        "select" => {
            args.push_back(json_to_lua(lua, &required("name")?)?);
            args.push_back(json_to_lua(
                lua,
                &json!({"save": object.get("save").and_then(J::as_bool).unwrap_or(false)}),
            )?);
            "select"
        }
        "preview" | "unregister" => {
            args.push_back(json_to_lua(lua, &required("name")?)?);
            action
        }
        "register" => {
            args.push_back(json_to_lua(lua, &required("definition")?)?);
            "register"
        }
        "override" => {
            args.push_back(json_to_lua(lua, &required("id")?)?);
            args.push_back(json_to_lua(lua, &required("styles")?)?);
            "override"
        }
        "reset" => {
            args.push_back(json_to_lua(lua, &required("id")?)?);
            "reset"
        }
        _ => anyhow::bail!("unknown theme method"),
    };
    let f: Function = service.get(function)?;
    let result: Value = f.call_async(args).await?;
    if matches!(action, "register" | "override") {
        let get: Function = service.get("get")?;
        let snapshot: Value = get.call_async((service, conn.ctx.clone())).await?;
        return Ok(lua_to_json(lua, snapshot)?);
    }
    Ok(lua_to_json(lua, result)?)
}
