//! Connection-owned Markdown documents. Uses the same scoped presenter service as the TUI.
use super::*;
use mare_shared::lua::strict_lua_to_json;

fn snapshot(lua: &mlua::Lua, value: Table) -> mlua::Result<J> {
    let ui: Table = lua.globals().get::<Table>("mare")?.get("ui")?;
    let encode: Function = ui.get("node_to_wire")?;
    let source: String = value.get("source")?;
    let encoded = encode.call::<Value>(value.get::<Value>("node")?).and_then(|wire| strict_lua_to_json(lua, wire));
    fn has_resource(value: &J) -> bool {
        match value {
            J::Object(object) => object.contains_key("resource") || object.values().any(has_resource),
            J::Array(values) => values.iter().any(has_resource),
            _ => false,
        }
    }
    let encoded = encoded.and_then(|node| {
        if has_resource(&node) && !value.get::<Option<bool>>("supports_artifact_images")?.unwrap_or(false) {
            Err(mlua::Error::runtime("client did not negotiate artifact images"))
        } else {
            Ok(node)
        }
    });
    let (node, diagnostic, enhanced) = match encoded {
        Ok(node) => (node, value.get("diagnostic")?, value.get("enhanced")?),
        Err(_) => (
            json!({"type":"markdown", "text":source}),
            Some("Presentation is not transferable; complete source is shown.".into()),
            false,
        ),
    };
    let result = proto::MarkdownPresentation {
        id: value.get("id")?,
        source,
        revision: value.get("revision")?,
        generation: value.get("generation")?,
        session_id: value.get("session_id")?,
        session_generation: value.get("session_generation")?,
        pending: value.get("pending")?,
        enhanced,
        diagnostic,
        node,
    };
    serde_json::to_value(result).map_err(mlua::Error::external)
}

fn valid_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
        anyhow::bail!("invalid document id");
    }
    Ok(())
}
pub(super) async fn handle(conn: &Rc<Conn>, method: &str, params: &Option<J>) -> Result<J> {
    let lua = conn.host.lua();
    let service = conn.host.service_table("ui").ok_or_else(|| anyhow::anyhow!("UI service unavailable"))?;
    if method == methods::MARKDOWN_PRESENTERS {
        let _: proto::EmptyParams = params_req(params).map_err(anyhow::Error::msg)?;
        let f: Function = service.get("markdown_presenters")?;
        let entries: Table = f.call_async((service.clone(), conn.ctx.clone())).await?;
        let mut result = Vec::new();
        for value in entries.sequence_values::<Table>() {
            let value = value?;
            result.push(proto::MarkdownPresenter {
                language: value.get("language")?,
                preview: value.get("preview")?,
                requires_artifact_images: value.get::<Option<bool>>("requires_artifact_images")?.unwrap_or(false),
                timeout_ms: value.get("timeout_ms")?,
            });
        }
        return Ok(serde_json::to_value(result)?);
    }
    let id = if method == methods::MARKDOWN_PRESENT {
        let p: proto::MarkdownPresentParams = params_req(params).map_err(anyhow::Error::msg)?;
        valid_id(&p.id)?;
        if p.source.len() > 8 * 1024 * 1024 {
            anyhow::bail!("Markdown source exceeds 8 MiB");
        }
        let opts = lua.create_table()?;
        opts.set("replay", p.replay)?;
        if let Some(v) = p.viewport {
            if v.width.is_some_and(|n| n == 0 || n > 10000) || v.height.is_some_and(|n| n == 0 || n > 10000) {
                anyhow::bail!("invalid viewport size");
            }
            let viewport = lua.create_table()?;
            viewport.set("width", v.width)?;
            viewport.set("height", v.height)?;
            viewport.set("supports_images", v.supports_images)?;
            viewport.set("supports_artifact_images", v.supports_artifact_images)?;
            opts.set("viewport", viewport)?;
        }
        let weak = Rc::downgrade(conn);
        opts.set(
            "on_update",
            lua.create_function(move |lua, (_, _, value): (Value, u64, Table)| {
                if let Some(conn) = weak.upgrade()
                    && !conn.closed.get()
                {
                    conn.notify(methods::MARKDOWN_CHANGED, snapshot(lua, value)?);
                }
                Ok(())
            })?,
        )?;
        let f: Function = service.get("markdown_document")?;
        let _: MultiValue = f.call_async((service.clone(), conn.ctx.clone(), p.id.clone(), p.source, opts)).await?;
        p.id
    } else {
        let p: proto::MarkdownIdParams = params_req(params).map_err(anyhow::Error::msg)?;
        valid_id(&p.id)?;
        match method {
            methods::MARKDOWN_CANCEL | methods::MARKDOWN_RELEASE => {
                let name = if method == methods::MARKDOWN_CANCEL { "markdown_cancel" } else { "markdown_forget" };
                let f: Function = service.get(name)?;
                let changed: bool = f.call_async((service, conn.ctx.clone(), p.id)).await?;
                return Ok(json!({"ok": changed}));
            }
            methods::MARKDOWN_SNAPSHOT => p.id,
            _ => anyhow::bail!("unknown Markdown operation"),
        }
    };
    let f: Function = service.get("markdown_snapshot")?;
    let current: Option<Table> = f.call_async((service, conn.ctx.clone(), id)).await?;
    current.map(|value| snapshot(lua, value)).transpose().map(|value| value.unwrap_or(J::Null)).map_err(Into::into)
}
