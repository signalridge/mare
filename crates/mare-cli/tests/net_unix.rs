//! `mare.net.unix` against a fake line-protocol server, and the public `ui/wait-start` /
//! `ui/wait-end` events around (replaceable) `mare.ui.select/input/confirm`.
// Unix shells, sockets and process groups; Windows has its own backends (SPEC §2.2)
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

async fn eval<T: mlua::FromLuaMulti>(h: &Host, code: &str) -> T {
    h.lua().load(code).set_name("=test").eval_async::<T>().await.unwrap()
}

#[tokio::test]
async fn net_unix_and_wait_events() {
    tokio::task::LocalSet::new().run_until(inner()).await
}

async fn inner() {
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let cwd = std::fs::canonicalize(home.path()).unwrap();

    // fake server: echoes each request line back as {"ok":<line>}; the "silent" method never answers
    let sock = home.path().join("s.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            std::thread::spawn(move || {
                let mut w = stream.try_clone().unwrap();
                for line in BufReader::new(stream).lines() {
                    let Ok(line) = line else { break };
                    if line.contains("silent") {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        continue;
                    }
                    let _ = writeln!(w, "{{\"ok\":{line}}}");
                }
            });
        }
    });

    let h = Host::new(HostOptions {
        cwd,
        mode: Mode::Print,
        config: serde_json::json!({ "model": "faux/echo" }),
        load_init: false,
        project_trusted: false,
        args: serde_json::json!({}),
        no_user_plugins: true,
    })
    .await
    .unwrap();
    h.lua().globals().set("SOCK", sock.to_string_lossy().to_string()).unwrap();

    // one-shot request, persistent connection, timeout, connect failure — failures are `nil, err`
    let (one, a, b, timeout_err, missing_err): (String, String, String, String, String) = eval(
        &h,
        r#"
        local u = mare.net.unix
        local one = u.request(SOCK, '{"id":1}', { timeout_ms = 1000 })
        local c = assert(u.connect(SOCK, { timeout_ms = 1000 }))
        assert(c:write_line('{"id":2}'))
        local a = c:read_line({ timeout_ms = 1000 })
        assert(c:write_line('{"id":3}\n'))
        local b = c:read_line({ timeout_ms = 1000 })
        c:close()
        local r, terr = u.request(SOCK, '{"method":"silent"}', { timeout_ms = 200 })
        assert(r == nil)
        local _, merr = u.connect(SOCK .. ".missing", { timeout_ms = 200 })
        return one, a, b, terr, merr
    "#,
    )
    .await;
    assert_eq!(one, r#"{"ok":{"id":1}}"#);
    assert_eq!((a.as_str(), b.as_str()), (r#"{"ok":{"id":2}}"#, r#"{"ok":{"id":3}}"#));
    assert_eq!(timeout_err, "timeout");
    assert!(!missing_err.is_empty());

    // listen: two concurrent clients each get their own handler call; 0600; close unlinks
    let lsock = home.path().join("peers/l.sock");
    h.lua().globals().set("LSOCK", lsock.to_string_lossy().to_string()).unwrap();
    let (r1, r2, busy): (String, String, bool) = eval(
        &h,
        r#"
        local u = mare.net.unix
        S = assert(u.listen(LSOCK, function(conn)
            local line = conn:read_line()
            conn:write_line("echo:" .. line)
            conn:close()
        end))
        local c1, c2 = assert(u.connect(LSOCK)), assert(u.connect(LSOCK))
        c2:write_line("b"); c1:write_line("a")
        local r1, r2 = c1:read_line(), c2:read_line()
        local again = u.listen(LSOCK, function() end)   -- live socket: refused
        return r1, r2, again == nil
    "#,
    )
    .await;
    assert_eq!((r1.as_str(), r2.as_str(), busy), ("echo:a", "echo:b", true));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&lsock).unwrap().permissions().mode() & 0o777, 0o600);
    eval::<()>(&h, "S:close()").await;
    assert!(!lsock.exists());

    // wait events: emitted once per outermost call (confirm → select is one wait), also for a
    // replaced implementation and after an RPC-style save/restore of the function
    h.lua().globals().set("C", mare_kernel::root_ctx(&h.kernel).unwrap()).unwrap();
    let log: Vec<String> = eval(
        &h,
        r#"
        local log = {}
        C:on("ui/wait-start", function(e) log[#log + 1] = "start:" .. e.kind .. ":" .. tostring(e.title) end)
        C:on("ui/wait-end", function(e) log[#log + 1] = "end:" .. e.kind end)
        mare.ui.select = function(opts) return 1 end
        assert(mare.ui.confirm("Push?") == true)
        local saved = mare.ui.input            -- what a frontend saves before forwarding
        mare.ui.input = function() return "pw" end
        assert(mare.ui.input({ title = "Password" }) == "pw")
        mare.ui.input = saved                  -- restoring must not double-wrap
        mare.ui.input = function() return "x" end
        mare.ui.input({ title = "Again" })
        return log
    "#,
    )
    .await;
    assert_eq!(
        log,
        ["start:confirm:Push?", "end:confirm", "start:input:Password", "end:input", "start:input:Again", "end:input"]
    );
    h.shutdown().await;
}
