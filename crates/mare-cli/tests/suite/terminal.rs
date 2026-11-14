#![cfg(unix)]

use std::io::BufReader;
use std::process::{Command, Stdio};

use mare_kernel::root_ctx;
use mlua::{ObjectLike, Value};
use serde_json::{Value as J, json};

use crate::common::*;

fn inject_terminal_proxy(host: &mare_host::Host, ctx: &mlua::AnyUserData) -> mlua::Table {
    match host.kernel.service_proxy("terminal", Value::UserData(ctx.clone())).unwrap() {
        Value::Table(t) => t,
        other => panic!("expected terminal proxy table, got {other:?}"),
    }
}

async fn call_proxy(proxy: &mlua::Table, method: &str, arg: Option<mlua::Table>) -> mlua::Result<mlua::Table> {
    let f: mlua::Function = proxy.get(method)?;
    match arg {
        Some(a) => f.call_async::<mlua::Table>((proxy.clone(), a)).await,
        None => f.call_async::<mlua::Table>(proxy.clone()).await,
    }
}

#[test]
fn lua_terminal_service_owner_isolation_and_dispose_cleanup() {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(local(async {
        let env = TestEnv::new().await;
        let host = env.host().no_session().build().await;
        let lua = host.lua();

        let ctx_a = root_ctx(&host.kernel).unwrap();
        let ctx_b = root_ctx(&host.kernel).unwrap();
        let id_a = ctx_a.get::<u64>("id").unwrap();
        let proxy_a = inject_terminal_proxy(&host, &ctx_a);
        let proxy_b = inject_terminal_proxy(&host, &ctx_b);

        let opts = lua.create_table().unwrap();
        opts.set("name", "owner-a").unwrap();
        opts.set("cmd", "sh").unwrap();
        opts.set("args", vec!["-c", "printf 'READY\\n'; exec tail -f /dev/null"]).unwrap();
        let opened = call_proxy(&proxy_a, "open", Some(opts)).await.unwrap();
        let sid: String = opened.get("session_id").unwrap();
        let pid: u32 = opened.get("pid").unwrap();
        assert_eq!(opened.get::<String>("status").unwrap(), "running");
        assert!(pid_alive(pid));

        assert_eq!(call_proxy(&proxy_a, "list", None).await.unwrap().len().unwrap(), 1);
        assert_eq!(call_proxy(&proxy_b, "list", None).await.unwrap().len().unwrap(), 0);

        for (method, extra) in [
            ("read", vec![]),
            ("send", vec![("text", "hi")]),
            ("signal", vec![("signal", "SIGTERM")]),
            ("close", vec![]),
        ] {
            let arg = lua.create_table().unwrap();
            arg.set("session_id", sid.as_str()).unwrap();
            for (k, v) in extra {
                arg.set(k, v).unwrap();
            }
            let err = call_proxy(&proxy_b, method, Some(arg)).await.unwrap_err().to_string();
            assert!(err.contains("unknown terminal session"), "{method}: {err}");
        }
        let resize_arg = lua.create_table().unwrap();
        resize_arg.set("session_id", sid.as_str()).unwrap();
        resize_arg.set("cols", 90).unwrap();
        resize_arg.set("rows", 30).unwrap();
        assert!(
            call_proxy(&proxy_b, "resize", Some(resize_arg))
                .await
                .unwrap_err()
                .to_string()
                .contains("unknown terminal session")
        );

        host.kernel.dispose_ctx(id_a).await;
        assert!(!pid_alive(pid), "disposing owner ctx must stop all owned terminal processes");
    }));
}

#[test]
fn lua_terminal_read_offset_truncation_and_exit_status() {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(local(async {
        let env = TestEnv::new().await;
        let host = env.host().no_session().build().await;
        let lua = host.lua();

        let ctx = root_ctx(&host.kernel).unwrap();
        let proxy = inject_terminal_proxy(&host, &ctx);

        let opts = lua.create_table().unwrap();
        opts.set("cmd", "sh").unwrap();
        opts.set("args", vec!["-c", "printf 'line1\\nline2\\nline3\\nline4\\nline5\\n'; exit 7"]).unwrap();
        let opened = call_proxy(&proxy, "open", Some(opts)).await.unwrap();
        let sid: String = opened.get("session_id").unwrap();

        let mut last = opened;
        for _ in 0..32 {
            if last.get::<String>("status").unwrap() == "exited" {
                break;
            }
            let arg = lua.create_table().unwrap();
            arg.set("session_id", sid.as_str()).unwrap();
            arg.set("wait_ms", 5000).unwrap();
            last = call_proxy(&proxy, "read", Some(arg)).await.unwrap();
        }
        assert_eq!(last.get::<String>("status").unwrap(), "exited");
        assert_eq!(last.get::<Option<u32>>("exit_code").unwrap(), Some(7));
        assert_eq!(last.get::<Option<i32>>("exit_signal").unwrap(), None);

        // Line-offset pagination via VT page
        let page_arg = lua.create_table().unwrap();
        page_arg.set("session_id", sid.as_str()).unwrap();
        page_arg.set("offset", 1).unwrap();
        page_arg.set("count", 2).unwrap();
        let paged = call_proxy(&proxy, "read", Some(page_arg)).await.unwrap();
        assert_eq!(paged.get::<usize>("line_begin").unwrap(), 1);
        assert!(paged.get::<usize>("total_lines").unwrap() >= 5);

        // Byte cap truncation
        let cap_arg = lua.create_table().unwrap();
        cap_arg.set("session_id", sid.as_str()).unwrap();
        cap_arg.set("cursor", 0).unwrap();
        cap_arg.set("max_bytes", 6).unwrap();
        let capped = call_proxy(&proxy, "read", Some(cap_arg)).await.unwrap();
        assert!(capped.get::<bool>("truncated").unwrap());
        let head = capped.get::<String>("text").unwrap();
        assert_eq!(head.len(), 6, "{head:?}");
        let next_cursor = capped.get::<u64>("next_cursor").unwrap();
        assert_eq!(next_cursor, 6);

        let rest_arg = lua.create_table().unwrap();
        rest_arg.set("session_id", sid.as_str()).unwrap();
        rest_arg.set("cursor", next_cursor).unwrap();
        let rest = call_proxy(&proxy, "read", Some(rest_arg)).await.unwrap();
        assert!(rest.get::<String>("text").unwrap().contains("line5"));

        let close_arg = lua.create_table().unwrap();
        close_arg.set("session_id", sid.as_str()).unwrap();
        let closed = call_proxy(&proxy, "close", Some(close_arg)).await.unwrap();
        assert!(closed.get::<bool>("stopped").unwrap());
    }));
}

#[test]
fn lua_terminal_oversized_chunk_preserves_tail_without_dropping_whole_chunk() {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(local(async {
        let env = TestEnv::new().await;
        let host = env.host().no_session().build().await;
        let lua = host.lua();

        let ctx = root_ctx(&host.kernel).unwrap();
        let proxy = inject_terminal_proxy(&host, &ctx);

        let opts = lua.create_table().unwrap();
        opts.set("cmd", "sh").unwrap();
        opts.set("buffer_bytes", 1024).unwrap();
        opts.set("args", vec!["-c", "python3 -c 'import sys; sys.stdout.write(\"A\" * 2000 + \"TAIL_MARKER\\n\")'"])
            .unwrap();
        let opened = call_proxy(&proxy, "open", Some(opts)).await.unwrap();
        let sid: String = opened.get("session_id").unwrap();

        let mut last = opened;
        for _ in 0..32 {
            if last.get::<String>("status").unwrap() == "exited" {
                break;
            }
            let arg = lua.create_table().unwrap();
            arg.set("session_id", sid.as_str()).unwrap();
            arg.set("wait_ms", 5000).unwrap();
            last = call_proxy(&proxy, "read", Some(arg)).await.unwrap();
        }
        assert_eq!(last.get::<String>("status").unwrap(), "exited");

        let read_arg = lua.create_table().unwrap();
        read_arg.set("session_id", sid.as_str()).unwrap();
        read_arg.set("cursor", 0).unwrap();
        let res = call_proxy(&proxy, "read", Some(read_arg)).await.unwrap();
        assert!(res.get::<bool>("truncated").unwrap());
        let text = res.get::<String>("text").unwrap();
        assert!(!text.is_empty(), "oversized chunk must not be dropped whole");
        assert!(text.len() <= 1024, "retained buffer must respect log_limit: {}", text.len());
        assert!(text.contains("TAIL_MARKER"), "expected tail in {text:?}");
    }));
}

#[test]
fn lua_terminal_multibyte_utf8_pagination_with_max_bytes_one_advances_cursor() {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(local(async {
        let env = TestEnv::new().await;
        let host = env.host().no_session().build().await;
        let lua = host.lua();

        let ctx = root_ctx(&host.kernel).unwrap();
        let proxy = inject_terminal_proxy(&host, &ctx);

        let opts = lua.create_table().unwrap();
        opts.set("cmd", "sh").unwrap();
        opts.set("emulate", false).unwrap();
        opts.set("args", vec!["-c", "printf '你好world\\n'"]).unwrap();
        let opened = call_proxy(&proxy, "open", Some(opts)).await.unwrap();
        let sid: String = opened.get("session_id").unwrap();

        let mut last = opened;
        for _ in 0..32 {
            if last.get::<String>("status").unwrap() == "exited" {
                break;
            }
            let arg = lua.create_table().unwrap();
            arg.set("session_id", sid.as_str()).unwrap();
            arg.set("wait_ms", 5000).unwrap();
            last = call_proxy(&proxy, "read", Some(arg)).await.unwrap();
        }
        assert_eq!(last.get::<String>("status").unwrap(), "exited");
        let end_cursor = last.get::<u64>("cursor").unwrap();
        assert!(end_cursor >= "你好world".len() as u64);

        let mut cursor = 0u64;
        let mut collected = String::new();
        for _ in 0..64 {
            if cursor >= end_cursor {
                break;
            }
            let arg = lua.create_table().unwrap();
            arg.set("session_id", sid.as_str()).unwrap();
            arg.set("cursor", cursor).unwrap();
            arg.set("max_bytes", 1).unwrap();
            let page = call_proxy(&proxy, "read", Some(arg)).await.unwrap();
            let next_cursor = page.get::<u64>("next_cursor").unwrap();
            assert!(next_cursor > cursor, "cursor stalled at {cursor}: {page:?}");
            collected.push_str(&page.get::<String>("text").unwrap());
            cursor = next_cursor;
        }
        assert_eq!(cursor, end_cursor);
        assert!(collected.contains("你好world"), "{collected:?}");
    }));
}

#[test]
fn rpc_terminal_lifecycle_offset_truncation_signal_resize_and_disconnect_cleanup() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(&script, "[]").unwrap();

    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--no-session", "--model", "faux/echo", "--no-plugins"])
        .current_dir(work.path())
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({}), |_| J::Null);
    let methods = init["result"]["capabilities"]["methods"].as_array().unwrap();
    for required in [
        "terminal.open",
        "terminal.send",
        "terminal.read",
        "terminal.signal",
        "terminal.resize",
        "terminal.close",
        "terminal.list",
    ] {
        assert!(methods.iter().any(|m| m.as_str() == Some(required)), "missing {required}");
    }

    let open = rpc.call(
        "terminal.open",
        json!({
            "name": "rpc-shell",
            "cmd": "sh",
            "args": ["-c", "printf 'RPC_READY\\n'; while IFS= read -r line; do printf 'ECHO:%s\\n' \"$line\"; [ \"$line\" = quit ] && exit 42; done"],
            "cols": 80,
            "rows": 24
        }),
        |_| J::Null,
    );
    let sid = open["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{open}")).to_string();
    assert_eq!(open["result"]["status"], "running");

    let list = rpc.call("terminal.list", json!({}), |_| J::Null);
    assert_eq!(list["result"]["sessions"].as_array().unwrap().len(), 1);

    let resized = rpc.call("terminal.resize", json!({ "sessionId": sid, "cols": 100, "rows": 30 }), |_| J::Null);
    assert_eq!(resized["result"]["ok"], true);
    assert_eq!(resized["result"]["cols"], 100);
    assert_eq!(resized["result"]["rows"], 30);

    let mut sent =
        rpc.call("terminal.send", json!({ "sessionId": sid, "text": "hello", "submit": true, "waitMs": 5000 }), |_| {
            J::Null
        });
    let mut seen = sent["result"]["output"].as_str().unwrap_or("").to_string();
    let mut cursor = sent["result"]["nextCursor"].as_u64().unwrap();
    while !seen.contains("ECHO:hello") {
        let r = rpc.call("terminal.read", json!({ "sessionId": sid, "cursor": cursor, "waitMs": 5000 }), |_| J::Null);
        seen.push_str(r["result"]["text"].as_str().unwrap_or(""));
        cursor = r["result"]["nextCursor"].as_u64().unwrap();
    }

    let capped = rpc.call(
        "terminal.read",
        json!({ "sessionId": sid, "offset": 0, "count": 5, "maxBytes": 8, "screen": true }),
        |_| J::Null,
    );
    assert_eq!(capped["result"]["truncated"], true, "{capped}");
    assert!(capped["result"]["text"].as_str().unwrap().len() <= 8);
    assert!(capped["result"]["screen"].is_string());

    sent =
        rpc.call("terminal.send", json!({ "sessionId": sid, "text": "quit", "submit": true, "waitMs": 5000 }), |_| {
            J::Null
        });
    while sent["result"]["status"] != "exited" {
        sent = rpc.call("terminal.read", json!({ "sessionId": sid, "waitMs": 5000 }), |_| J::Null);
    }
    assert_eq!(sent["result"]["exitCode"], 42, "{sent}");

    let closed = rpc.call("terminal.close", json!({ "sessionId": sid }), |_| J::Null);
    assert_eq!(closed["result"]["stopped"], true);

    // Signal foreground command & verify cleanup on disconnect/shutdown
    let open2 = rpc.call(
        "terminal.open",
        json!({ "cmd": "sh", "args": ["-c", "printf 'SIG_READY\\n'; exec tail -f /dev/null"] }),
        |_| J::Null,
    );
    let sid2 = open2["result"]["sessionId"].as_str().unwrap().to_string();
    let pid2 = open2["result"]["pid"].as_u64().unwrap() as u32;
    let mut ready = String::new();
    let mut c2 = 0u64;
    while !ready.contains("SIG_READY") {
        let r = rpc.call("terminal.read", json!({ "sessionId": sid2, "cursor": c2, "waitMs": 5000 }), |_| J::Null);
        ready.push_str(r["result"]["text"].as_str().unwrap_or(""));
        c2 = r["result"]["nextCursor"].as_u64().unwrap();
    }
    let sig = rpc.call("terminal.signal", json!({ "sessionId": sid2, "signal": "SIGTERM" }), |_| J::Null);
    assert_eq!(sig["result"]["delivered"], true, "{sig}");
    assert!(sig["result"]["targetPgid"].as_u64().unwrap() > 0);

    // Leave open3 running and verify shutdown disposes connection ctx and kills it
    let open3 = rpc.call("terminal.open", json!({ "cmd": "tail", "args": ["-f", "/dev/null"] }), |_| J::Null);
    let pid3 = open3["result"]["pid"].as_u64().unwrap() as u32;
    assert!(pid_alive(pid3));

    let _ = rpc.call("shutdown", json!({}), |_| J::Null);
    drop(rpc);
    let status = child.wait().unwrap();
    assert!(status.success(), "{status:?}");
    assert!(!pid_alive(pid2));
    assert!(!pid_alive(pid3), "RPC shutdown/disconnect must stop owner-bound terminal processes");
}
