//! Regression tests for the review findings: persistence barrier, single-write session entries,
//! bounded process waits, complete spill files, safe readonly default, structured truncation and
//! two-layer (`lua/`) plugins with reload. One test fn: MARE_HOME is process-wide.
// Unix shells, sockets and process groups; Windows has its own backends (SPEC §2.2)
#![cfg(unix)]

use std::path::Path;

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

async fn host(home: &Path, cwd: &Path, config: serde_json::Value, user_plugins: bool) -> std::sync::Arc<Host> {
    unsafe { std::env::set_var("MARE_HOME", home) };
    Host::new(HostOptions {
        cwd: cwd.to_path_buf(),
        mode: Mode::Print,
        config,
        load_init: false,
        project_trusted: false,
        args: serde_json::json!({}),
        no_user_plugins: !user_plugins,
    })
    .await
    .unwrap()
}

async fn eval<T: mlua::FromLuaMulti>(h: &Host, code: &str) -> T {
    h.lua().load(code).set_name("=test").eval_async::<T>().await.unwrap()
}

#[tokio::test]
async fn review_fixes() {
    tokio::task::LocalSet::new().run_until(inner()).await
}

async fn inner() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(work.path()).unwrap();

    // --- #8: every session entry is written exactly once ------------------------------------
    let h = host(home.path(), &cwd, serde_json::json!({ "model": "faux/echo" }), false).await;
    h.prompt("one", serde_json::json!({})).await.unwrap();
    h.prompt("two", serde_json::json!({})).await.unwrap();
    let path: String = {
        h.lua().globals().set("S", h.service_table("session").unwrap()).unwrap();
        eval(&h, "return S:info(nil).path").await
    };
    h.shutdown().await;
    let ids: Vec<String> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| v.get("id").and_then(|i| i.as_str()).map(str::to_string))
        .collect();
    let mut uniq = ids.clone();
    uniq.sort();
    uniq.dedup();
    assert_eq!(ids.len(), uniq.len(), "duplicate entries in {path}: {ids:?}");

    // --- #2: a failing session write stops the run before any tool runs ---------------------
    let marker = cwd.join("tool-ran");
    let script = serde_json::json!([
        { "tool_calls": [{ "name": "bash", "arguments": { "command": format!("touch {}", marker.display()) } }] },
        { "text": "done" }
    ]);
    let ro_home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ro_home.path().join("state")).unwrap();
    // a regular file where the sessions dir belongs: the per-cwd session dir can't be created and
    // every session write fails (unlike permission bits, this also holds when running as root)
    std::fs::write(ro_home.path().join("state/sessions"), "").unwrap();
    let h = host(
        ro_home.path(),
        &cwd,
        serde_json::json!({ "model": "faux/echo", "plugins": { "provider-faux": { "script": script } } }),
        false,
    )
    .await;
    let res = h.prompt("touch it", serde_json::json!({})).await.unwrap();
    assert!(res["error"].as_str().unwrap_or("").contains("session write failed"), "{res}");
    assert!(!marker.exists(), "a tool ran although the session could not be persisted");
    h.shutdown().await;

    // --- #3 / #9 / #4 / #6 via the primitives and the tools service --------------------------
    let h = host(home.path(), &cwd, serde_json::json!({ "model": "faux/echo" }), false).await;
    h.lua().globals().set("T", h.service_table("tools").unwrap()).unwrap();
    h.lua().globals().set("C", mare_kernel::root_ctx(&h.kernel).unwrap()).unwrap();
    let spill = cwd.join("spill.log");
    h.lua().globals().set("SPILL", spill.to_string_lossy().to_string()).unwrap();
    let (timed_out, elapsed): (bool, f64) = eval(
        &h,
        r#"
        local t0 = mare.task.clock()
        local r = mare.proc.run({ cmd = "sh", args = { "-c", "exec >&- 2>&-; sleep 30" }, timeout_ms = 300 })
        return r.timed_out, mare.task.clock() - t0
    "#,
    )
    .await;
    assert!(timed_out && elapsed < 5000.0, "wait after closed streams ignored the deadline ({elapsed}ms)");

    let (dropped, in_mem): (i64, usize) = eval(
        &h,
        r#"
        local r = mare.proc.run({ cmd = "sh", args = { "-c", "seq 1 50000" }, max_output = 1000, spill = SPILL })
        return r.dropped, #r.stdout
    "#,
    )
    .await;
    assert!(dropped > 0 && in_mem <= 1000);
    let lines = std::fs::read_to_string(&spill).unwrap().lines().count();
    assert_eq!(lines, 50000, "spill file must hold the complete output");

    let readonly: bool = eval(
        &h,
        r#"
        T:command(C, { name = "fmt", description = "format", command = { "true" } })
        return T:readonly(nil, "fmt")
    "#,
    )
    .await;
    assert!(!readonly, "command tools must not default to readonly");

    let (total_len, truncated): (usize, bool) = eval(
        &h,
        r#"
        T:register(C, "big", {
            description = "x", parameters = { type = "object", properties = {} },
            execute = function()
                return { content = { { type = "text", text = string.rep("line\n", 10000) },
                                     { type = "text", text = string.rep("more\n", 10000) } } }
            end,
        })
        local r = T:execute(nil, { id = "1", name = "big", arguments = {} }, {})
        local n = 0
        for _, b in ipairs(r.content) do n = n + #b.text end
        return n, r.truncated == true
    "#,
    )
    .await;
    assert!(truncated && total_len <= 52 * 1024, "structured results bypassed truncation ({total_len} bytes)");
    h.shutdown().await;

    // --- #5: two-layer plugin: init.lua registers, lua/ holds the implementation ------------
    let pdir = home.path().join("config/plugins/review");
    std::fs::create_dir_all(pdir.join("lua/review")).unwrap();
    std::fs::write(
        pdir.join("init.lua"),
        r#"return { name = "review", provide = { "review" }, apply = function(ctx)
             ctx:provide("review", { run = function() return require("review.run").go() end })
           end }"#,
    )
    .unwrap();
    std::fs::write(pdir.join("lua/review/run.lua"), r#"return { go = function() return "v1" end }"#).unwrap();
    let h = host(home.path(), &cwd, serde_json::json!({ "model": "faux/echo" }), true).await;
    assert!(h.kernel.problems().is_empty(), "{:?}", h.kernel.problems());
    h.lua().globals().set("R", h.kernel.service("review").unwrap()).unwrap();
    let v1: String = eval(&h, "return R.run()").await;
    assert_eq!(v1, "v1");
    // edit the implementation; /reload of the plugin must pick it up (package.loaded cleared)
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(pdir.join("lua/review/run.lua"), r#"return { go = function() return "v2!" end }"#).unwrap();
    h.kernel.reload(Some("review")).await.unwrap();
    h.lua().globals().set("R", h.kernel.service("review").unwrap()).unwrap();
    let v2: String = eval(&h, "return R.run()").await;
    assert_eq!(v2, "v2!");
    h.shutdown().await;
}
