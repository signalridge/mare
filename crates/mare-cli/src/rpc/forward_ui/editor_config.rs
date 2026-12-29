//! `mare.ui.editor_config` mirrored to the shell state and broadcast to UI clients.

use super::*;

pub(super) fn mirror(
    rpc: &Rc<RpcRuntime>,
    session_id: &str,
    host: &Arc<Host>,
    lua: &mlua::Lua,
    ui: &Table,
) -> mlua::Result<()> {
    let wr = Rc::downgrade(rpc);
    let wh = Arc::downgrade(host);
    let ec_sid = session_id.to_string();
    set_ui_sync_fn(lua, ui, "editor_config", move |_, t: Table| {
        if let (Some(rpc), Some(host)) = (wr.upgrade(), wh.upgrade()) {
            let sid = current_session_id(&host, &ec_sid);
            let params = proto::UiEditorConfigParams {
                session_id: Some(sid),
                prompt: t.get("prompt")?,
                placeholder: t.get("placeholder")?,
                busy_placeholder: t.get("busy_placeholder")?,
                border: t.get("border")?,
                suggestion: mare_shared::ui::suggestion_arg(&t)?,
            };
            host.shell.set_editor_config(&params);
            rpc.broadcast_ui(&host, methods::UI_EDITOR_CONFIG, serde_json::to_value(params).unwrap_or(J::Null));
        }
        Ok(())
    })
}
