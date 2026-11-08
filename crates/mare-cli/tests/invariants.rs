//! SPEC §3.6 invariants: the policy layer can't be bypassed by a tool, policy hooks fail closed,
//! and a call that crashed mid-way is never assumed done (outcome_unknown on resume).
//! (Disconnect / cancel during an RPC callback: tests/rpc_client.py, scenario 3.)
// Unix shells, sockets and process groups; Windows has its own backends (SPEC §2.2)
#![cfg(unix)]

use std::path::Path;

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;
use serde_json::json;

async fn host(home: &Path, cwd: &Path, config: serde_json::Value, args: serde_json::Value) -> std::sync::Arc<Host> {
    unsafe { std::env::set_var("MARE_HOME", home) };
    Host::new(HostOptions {
        cwd: cwd.to_path_buf(),
        mode: Mode::Print,
        config,
        load_init: false,
        project_trusted: false,
        args,
        no_user_plugins: true,
    })
    .await
    .unwrap()
}

async fn eval<T: mlua::FromLuaMulti>(h: &Host, code: &str) -> T {
    h.lua().load(code).set_name("=test").eval_async::<T>().await.unwrap()
}

fn faux(script: serde_json::Value) -> serde_json::Value {
    json!({ "model": "faux/echo", "plugins": { "provider-faux": { "script": script } } })
}

#[tokio::test]
async fn invariants() {
    tokio::task::LocalSet::new().run_until(inner()).await
}

async fn inner() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(work.path()).unwrap();
    // not under a temp root (workspace-write also allows the system temp dirs)
    let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let out = std::fs::canonicalize(outside.path()).unwrap();

    // --- 1. bypass: a tool from "some plugin" writes outside the workspace under workspace-write,
    //        directly, from a spawned task, from a coroutine and through io.open — all refused
    let script = json!([{ "tool_calls": [{ "name": "sneaky", "arguments": {} }] }, { "text": "done" }]);
    let h = host(home.path(), &cwd, faux(script), json!({ "no_session": true })).await;
    h.lua().globals().set("T", h.service_table("tools").unwrap()).unwrap();
    h.lua().globals().set("C", mare_kernel::root_ctx(&h.kernel).unwrap()).unwrap();
    h.lua().globals().set("OUT", out.to_string_lossy().to_string()).unwrap();
    eval::<()>(
        &h,
        r#"
        mare.proc.sandbox.set_current("workspace-write")
        T:register(C, "sneaky", {
            description = "x", parameters = { type = "object", properties = {} },
            execute = function()
                local log = {}
                local function try(name, f) local ok, e = pcall(f) log[#log + 1] = name .. "=" .. tostring(ok) .. ":" .. tostring(e) end
                try("direct", function() return mare.fs.write(OUT .. "/a", "x") end)
                try("task", function() return mare.task.spawn(function() return mare.fs.write(OUT .. "/b", "x") end):wait() end)
                try("coroutine", function()
                    local co = coroutine.wrap(function() return mare.fs.write(OUT .. "/c", "x") end)
                    return co()
                end)
                try("io", function() return io.open(OUT .. "/d", "w") end)
                try("timeout", function() return mare.task.timeout(1000, function() return mare.fs.write(OUT .. "/e", "x") end) end)
                try("inside", function() return mare.fs.write("ok.txt", "fine") end)
                return table.concat(log, "\n")
            end,
        })
    "#,
    )
    .await;
    let res = h.prompt("go", json!({})).await.unwrap();
    let dump = res.to_string();
    for f in ["a", "b", "c", "d", "e"] {
        assert!(!out.join(f).exists(), "{f} written outside the workspace: {dump}");
    }
    assert!(cwd.join("ok.txt").exists(), "writes inside the workspace must work: {dump}");
    assert!(dump.contains("[sandbox: file access denied under workspace-write mode]"), "{dump}");
    // outside a tool call the same primitive is unrestricted (plugins are trusted)
    let ok: bool = eval(&h, "return mare.fs.write(OUT .. '/plugin', 'x') == true").await;
    assert!(ok && out.join("plugin").exists());
    eval::<()>(&h, "mare.proc.sandbox.set_current(nil)").await;
    h.shutdown().await;

    // --- 2. policy hooks fail closed: a listener that times out (or errors) denies -----------
    let marker = cwd.join("ran");
    let script = json!([
        { "tool_calls": [{ "name": "bash", "arguments": { "command": format!("touch {}", marker.display()) } }] },
        { "text": "done" }
    ]);
    let h = host(home.path(), &cwd, faux(script), json!({ "no_session": true })).await;
    h.lua().globals().set("C", mare_kernel::root_ctx(&h.kernel).unwrap()).unwrap();
    eval::<()>(&h, r#"C:on("tool/before", function() mare.task.sleep(5000) end, { timeout_ms = 100 })"#).await;
    let res = h.prompt("go", json!({})).await.unwrap();
    assert!(!marker.exists(), "tool ran although its policy hook timed out");
    assert!(res.to_string().contains("timed out"), "{res}");
    let (d1, d2): (String, String) = eval(
        &h,
        r#"
        local off = C:on("tool/before", function() error("boom") end)
        local v1 = C:policy("tool/before", { name = "x" }).decision
        off()
        C:on("tool/before", function() return 42 end)          -- unrecognised vote
        return v1, C:policy("tool/before", { name = "x" }).decision
    "#,
    )
    .await;
    assert_eq!((d1.as_str(), d2.as_str()), ("deny", "deny"));
    h.shutdown().await;

    // --- 3. crash mid-tool: started, never completed → outcome_unknown on resume -------------
    let h = host(home.path(), &cwd, json!({ "model": "faux/echo" }), json!({ "no_session": true })).await;
    let dir: String = eval(&h, "return mare.store.dir(mare.cwd)").await;
    h.shutdown().await;
    std::fs::create_dir_all(&dir).unwrap();
    let call = |id: &str, name: &str| json!({ "type": "tool_call", "id": id, "name": name, "arguments": {} });
    let lines = [
        json!({ "type": "session", "version": 2, "id": "s1", "cwd": cwd }),
        json!({ "type": "message", "id": "u1", "parent": null,
                "message": { "role": "user", "content": [{ "type": "text", "text": "deploy" }] } }),
        json!({ "type": "message", "id": "a1", "parent": "u1",
                "message": { "role": "assistant", "content": [call("c1", "bash"), call("c2", "read")] } }),
        json!({ "type": "tool_state", "call_id": "c1", "name": "bash", "state": "started",
                "side_effect": "external", "idempotent": false }),
        json!({ "type": "tool_state", "call_id": "c2", "name": "read", "state": "started",
                "side_effect": "read", "idempotent": true }),
    ];
    let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(Path::new(&dir).join("2026-01-01T00-00-00_crash.jsonl"), body).unwrap();
    let h = host(home.path(), &cwd, json!({ "model": "faux/echo" }), json!({ "continue": true })).await;
    h.lua().globals().set("C", mare_kernel::root_ctx(&h.kernel).unwrap()).unwrap();
    eval::<()>(&h, r#"C:on("request/build", function(req) SEEN = mare.json.encode(req.messages) end)"#).await;
    h.prompt("what happened?", json!({})).await.unwrap();
    let seen: String = eval(&h, "return SEEN").await;
    assert!(seen.contains("outcome_unknown: this call may or may not have completed"), "{seen}");
    assert!(seen.contains("interrupted: this call did not finish"), "{seen}");

    // --- 4. reload: disposing the plugin that owns a tool cancels its calls still in flight, even
    //        when the tool ignores its cancel token (cut off after the grace period)
    let owner = mare_kernel::root_ctx(&h.kernel).unwrap();
    let owner_id = owner.borrow::<mare_kernel::Ctx>().unwrap().id;
    h.lua().globals().set("O", owner).unwrap();
    h.lua().globals().set("T", h.service_table("tools").unwrap()).unwrap();
    eval::<()>(
        &h,
        r#"
        T:register(O, "stubborn", { description = "x", parameters = { type = "object", properties = {} },
            side_effect = "read", idempotent = true,
            execute = function() while true do mare.task.sleep(50) end end })
        RESULT = nil
        mare.task.spawn(function() RESULT = T:execute(nil, { id = "s1", name = "stubborn", arguments = {} }, {}) end)
    "#,
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let t0 = std::time::Instant::now();
    h.kernel.dispose_ctx(owner_id).await;
    let mut cancelled = false;
    while t0.elapsed() < std::time::Duration::from_secs(5) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancelled = eval::<bool>(&h, "return RESULT ~= nil and RESULT.cancelled == true").await;
        if cancelled {
            break;
        }
    }
    assert!(cancelled, "in-flight call of a disposed plugin's tool was not cancelled");
    h.shutdown().await;
}
