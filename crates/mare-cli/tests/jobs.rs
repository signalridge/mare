//! Background jobs (SPEC §5.7): the ring-buffer primitive, bash run_in_background with a
//! completion notification that wakes the idle agent, and a foreground timeout that moves the
//! command to the background instead of killing it.
// Unix shells, sockets and process groups; Windows has its own backends (SPEC §2.2)
#![cfg(unix)]

use std::path::Path;
use std::time::Duration;

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

async fn host(home: &Path, cwd: &Path, config: serde_json::Value) -> std::sync::Arc<Host> {
    unsafe { std::env::set_var("MARE_HOME", home) };
    Host::new(HostOptions {
        cwd: cwd.to_path_buf(),
        mode: Mode::Print,
        config,
        load_init: false,
        project_trusted: false,
        args: serde_json::json!({}),
        no_user_plugins: true,
    })
    .await
    .unwrap()
}

async fn eval<T: mlua::FromLuaMulti>(h: &Host, code: &str) -> T {
    h.lua().load(code).set_name("=test").eval_async::<T>().await.unwrap()
}

#[tokio::test]
async fn jobs() {
    tokio::task::LocalSet::new().run_until(inner()).await
}

async fn inner() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(work.path()).unwrap();

    let script = serde_json::json!([
        // turn 1: start a background job, then stop
        { "tool_calls": [{ "name": "bash", "arguments": {
            "description": "Print a greeting later", "command": "sleep 0.3; echo hello-from-job",
            "run_in_background": true } }] },
        { "text": "started" },
        // turn 2 (prompt "slow"): a foreground command outlives its timeout
        { "tool_calls": [{ "name": "bash", "arguments": { "command": "echo early; sleep 1; echo late", "timeout_ms": 200 } }] },
        { "tool_calls": [{ "name": "job_list", "arguments": {} }] },
        { "text": "listed" }
    ]);
    let h = host(
        home.path(),
        &cwd,
        serde_json::json!({ "model": "faux/echo", "plugins": { "provider-faux": { "script": script } } }),
    )
    .await;
    assert!(h.kernel.problems().is_empty(), "{:?}", h.kernel.problems());

    // --- primitive: bounded ring, consuming cursor, read_at, dropped bytes -------------------
    let (dropped, tail_len, peek, done): (i64, usize, String, bool) = eval(
        &h,
        r#"
        local j = mare.proc.start({ cmd = "sh", args = { "-c", "printf 'abcdefghij'; seq 1 2000" }, buffer_bytes = 100 })
        local st = j:wait({ timeout_ms = 5000 })
        assert(st.state == "exited" and st.code == 0)
        local r = j:read({ max_bytes = 1000 })
        local p = j:read_at(0, { max_bytes = 3 })
        return r.dropped, #r.text, p.text, j:read().done
    "#,
    )
    .await;
    assert!(dropped > 0 && tail_len <= 100, "dropped={dropped} kept={tail_len}");
    assert_eq!(peek.len(), 3, "read_at clamps to the oldest held byte");
    assert!(done);

    // --- run_in_background → notification wakes the idle agent -------------------------------
    let res = h.prompt("go", serde_json::json!({})).await.unwrap();
    let out = res.to_string();
    assert!(out.contains("Started background job bash-"), "{out}");
    let mut woke = false;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let seen: bool = {
            h.lua().globals().set("A", h.service_table("agent").unwrap()).unwrap();
            eval(
                &h,
                r#"for _, m in ipairs(A:messages(nil)) do
                     if m.notification then
                       local t = m.content[1].text
                       if t:find("finished: completed", 1, true) and t:find("hello-from-job", 1, true) then return true end
                     end
                   end
                   return false"#,
            )
            .await
        };
        let busy: bool = eval(&h, "return A:busy(nil)").await;
        if seen && !busy {
            woke = true;
            break;
        }
    }
    assert!(woke, "completion notification (with inline output) did not reach the agent");
    // the wake-up ran a turn: the faux model answered after the notification
    let last_role: String = eval(&h, "local m = A:messages(nil); return m[#m].role").await;
    assert_eq!(last_role, "assistant");

    // --- foreground timeout moves the command to the background ------------------------------
    let res = h.prompt("slow", serde_json::json!({})).await.unwrap();
    let tool_text: String = eval(
        &h,
        r#"local out = {}
           for _, m in ipairs(A:messages(nil)) do
             if m.role == "tool_result" then
               for _, b in ipairs(m.content) do out[#out + 1] = b.text or "" end
             end
           end
           return table.concat(out, "\n---\n")"#,
    )
    .await;
    assert!(tool_text.contains("[still running after 200ms; moved to background job bash-"), "{tool_text}");
    assert!(tool_text.contains("early"), "output so far is attached: {tool_text}");
    assert!(tool_text.contains("[bash] running"), "job_list shows it: {tool_text}");
    assert!(res["error"].is_null(), "{res}");
    h.shutdown().await;
}
