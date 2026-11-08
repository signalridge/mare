//! Sub-session storage (SPEC §5.1/§5.12): a sub-agent's conversation is a normal session file
//! under `<session dir>/agents/<run>/`, readable while still being written; widgets get
//! `render(width, max_height)`.

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

async fn eval<T: mlua::FromLuaMulti>(h: &Host, code: &str) -> T {
    h.lua().load(code).set_name("=test").eval_async::<T>().await.unwrap()
}

#[tokio::test]
async fn sub_sessions() {
    tokio::task::LocalSet::new().run_until(inner()).await
}

async fn inner() {
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let cwd = std::fs::canonicalize(home.path()).unwrap();
    let h = Host::new(HostOptions {
        cwd: cwd.clone(),
        mode: Mode::Print,
        config: serde_json::json!({ "model": "faux/echo" }),
        load_init: false,
        project_trusted: false,
        args: serde_json::json!({}),
        no_user_plugins: true,
    })
    .await
    .unwrap();
    h.lua().globals().set("S", h.service_table("session").unwrap()).unwrap();
    h.lua().globals().set("U", h.service_table("ui").unwrap()).unwrap();
    h.lua().globals().set("C", mare_kernel::root_ctx(&h.kernel).unwrap()).unwrap();
    let (path, listed, roles, parent, mh): (String, usize, String, String, i64) = eval(
        &h,
        r#"
        local c = S:child(C, { run_id = "run1", seq = 2, label = "review api" })
        c.append({ type = "message", message = { role = "user", content = { { type = "text", text = "check it" } } } })
        c.append({ type = "message", message = { role = "assistant", content = { { type = "text", text = "ok" } } } })
        -- still open (locked for writing) but readable, and the transcript view can open it
        local entries = mare.store.read(c.path)
        S:open_transcript(C, c.path)
        local roles = {}
        for _, e in ipairs(entries) do
            if e.type == "message" then roles[#roles + 1] = e.message.role end
        end
        local got
        U:widget(C, "probe", { render = function(w, max_h) got = max_h; return ui.Line({}) end })
        return c.path, #S:children(C, "run1"), table.concat(roles, ","), entries[1].parent_session, got
    "#,
    )
    .await;
    assert!(path.contains("/agents/run1/002-review-api.jsonl"), "{path}");
    assert_eq!(listed, 1);
    assert_eq!(roles, "user,assistant");
    let sid: String = eval(&h, "return S:info(nil).id").await;
    assert_eq!(parent, sid);
    assert!(mh >= 1, "widget render got max_height {mh}");
    h.shutdown().await;
}
