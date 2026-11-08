//! OS sandbox primitive (SPEC §5.9): levels, path check, domain-filtering proxy, structured
//! denials and honest reporting. Enforcement needs seatbelt, so the spawn checks are macOS-only;
//! elsewhere the primitive must refuse instead of running unsandboxed.
// Unix shells, sockets and process groups; Windows has its own backends (SPEC §2.2)
#![cfg(unix)]

use std::path::Path;

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

async fn host(home: &Path, cwd: &Path) -> std::sync::Arc<Host> {
    unsafe { std::env::set_var("MARE_HOME", home) };
    Host::new(HostOptions {
        cwd: cwd.to_path_buf(),
        mode: Mode::Print,
        config: serde_json::json!({ "model": "faux/echo" }),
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
async fn sandbox_primitive() {
    tokio::task::LocalSet::new().run_until(inner()).await
}

async fn inner() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(work.path()).unwrap();
    let h = host(home.path(), &cwd).await;

    // path checks share the spawn policy's rules (usable without spawning)
    let (w_in, w_out, why, net_ok, net_bad): (bool, bool, String, bool, bool) = eval(
        &h,
        r#"
        local S = mare.proc.sandbox
        local pol = { level = "workspace-write", network = { allow = { "*.crates.io" } } }
        local a = S.check("write", "sub/new.txt", pol)
        local b, why = S.check("write", "/etc/mare-x", pol)
        return a, b, why, S.check("network", "static.crates.io", pol), S.check("network", "evil.com", pol)
    "#,
    )
    .await;
    assert!(w_in && !w_out && why.contains("outside the writable roots"), "{why}");
    assert!(net_ok && !net_bad);
    let bare_star: String = eval(
        &h,
        r#"local ok, e = pcall(mare.proc.sandbox.policy, { network = { allow = { "*" } } }) return tostring(e)"#,
    )
    .await;
    assert!(bare_star.contains("bare `*`"), "{bare_star}");

    // levels, escalation, the session's current policy (round-trippable), extra-root validation
    let (esc_same, esc_up, esc_down, cur_level, cur_marker, bad_root): (bool, bool, String, String, String, String) =
        eval(
            &h,
            r#"
        local S = mare.proc.sandbox
        local same = S.escalate("workspace-write", "workspace-write", "rebuild")
        local up = S.escalate("workspace-write", "danger-full-access", "push the release tag")
        local _, down = S.escalate("workspace-write", "read-only", "x")
        local cur = S.set_current({ level = "workspace-write", network = false })
        local again = S.set_current(S.current())          -- round trip
        assert(again.level == cur.level and #again.roots == #cur.roots)
        local level = S.current().level
        S.set_current(nil)
        local ok, e = pcall(S.set_current, { writable = { "/definitely/missing/dir" } })
        return not same.needs_approval, up.needs_approval, down, level, cur.marker, tostring(e)
    "#,
        )
        .await;
    assert!(esc_same && esc_up && esc_down.contains("not strictly wider"), "{esc_down}");
    assert_eq!(cur_level, "workspace-write");
    assert_eq!(cur_marker, "[sandbox: file access denied under workspace-write mode]");
    assert!(bad_root.contains("SANDBOX_INVALID_ROOT"), "{bad_root}");

    // no usable backend → refuse with SANDBOX_UNAVAILABLE, never run unconfined
    unsafe { std::env::set_var("MARE_SANDBOX_BACKEND", "none") };
    let (refused, ran): (String, bool) = eval(
        &h,
        &format!(
            r#"local ok, e = pcall(mare.proc.run, {{ cmd = "touch", args = {{ "{0}/unconfined" }}, sandbox = "workspace-write" }})
               return tostring(e), mare.fs.exists("{0}/unconfined")"#,
            cwd.display()
        ),
    )
    .await;
    unsafe { std::env::remove_var("MARE_SANDBOX_BACKEND") };
    assert!(refused.contains("SANDBOX_UNAVAILABLE") && !ran, "{refused}");

    let mechanism: String = eval(&h, "return mare.proc.sandbox.capabilities().mechanism").await;
    if mechanism == "none" {
        let err: String = eval(
            &h,
            r#"local ok, e = pcall(mare.proc.run, { cmd = "true", sandbox = "read-only" }) return tostring(e)"#,
        )
        .await;
        assert!(err.contains("SANDBOX_UNAVAILABLE"), "{err}");
        h.shutdown().await;
        return;
    }

    // any backend: writes inside the workspace work, outside they are a structured denial
    let (code, denied, marker, enforcement): (i64, String, String, String) = eval(
        &h,
        r#"
        local a = mare.proc.run({ cmd = "sh", args = { "-c", "echo hi > in-any.txt" }, sandbox = "workspace-write" })
        local b = mare.proc.run({ cmd = "sh", args = { "-c", "echo x > /usr/mare-sbx-x" }, sandbox = "workspace-write" })
        return a.code, tostring(b.sandbox_denied), tostring(b.sandbox_marker), a.sandbox.enforcement
    "#,
    )
    .await;
    assert_eq!(code, 0);
    assert!(!std::path::Path::new("/usr/mare-sbx-x").exists());
    assert_eq!(denied, "write");
    assert_eq!(marker, "[sandbox: file access denied under workspace-write mode]");
    assert!(enforcement == "full" || enforcement == "partial");

    if mechanism != "seatbelt" {
        h.shutdown().await;
        return;
    }

    // the sandbox failing to start is reported apart from a denial
    let (failed, no_denial): (String, bool) = eval(
        &h,
        r#"
        local r = mare.proc.run({ cmd = "true", sandbox = { profile = "(version 1)(this-is-not-sbpl)" } })
        return tostring(r.sandbox_marker), r.sandbox_denied == nil
    "#,
    )
    .await;
    assert!(failed.starts_with("[sandbox: failed to start (seatbelt)"), "{failed}");
    assert!(no_denial);

    // write inside the workspace works; outside is a structured `write` denial
    let outside =
        std::path::PathBuf::from(std::env::var("HOME").unwrap()).join(format!(".mare-sbx-{}", std::process::id()));
    h.lua().globals().set("OUTSIDE", outside.to_string_lossy().to_string()).unwrap();
    let (ok_code, denied, path, enforced): (i64, String, String, String) = eval(
        &h,
        r#"
        local a = mare.proc.run({ cmd = "sh", args = { "-c", "echo hi > inside.txt" }, sandbox = { level = "workspace-write" } })
        local b = mare.proc.run({ cmd = "touch", args = { OUTSIDE }, sandbox = { level = "workspace-write" } })
        return a.code, tostring(b.sandbox_denied), tostring(b.denial and b.denial.path), table.concat(b.sandbox.enforced, ",")
    "#,
    )
    .await;
    let leaked = outside.exists();
    let _ = std::fs::remove_file(&outside);
    assert!(!leaked, "write escaped the sandbox");
    assert_eq!(ok_code, 0);
    assert!(cwd.join("inside.txt").exists());
    assert_eq!((denied.as_str(), path.as_str()), ("write", outside.to_str().unwrap()));
    assert!(enforced.contains("write"), "{enforced}");

    // an ordinary failure is not a sandbox denial
    let plain: bool =
        eval(&h, r#"local r = mare.proc.run({ cmd = "sh", args = { "-c", "ls /nope" }, sandbox = "workspace-write" }) return r.sandbox_denied == nil"#)
            .await;
    assert!(plain);

    // network: only the proxy port is reachable; the proxy filters by domain and blocks local
    // addresses unless allow_local
    let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = srv.local_addr().unwrap().port();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for s in srv.incoming().flatten() {
            let mut s = s;
            let mut b = [0u8; 1024];
            let _ = s.read(&mut b);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok");
        }
    });
    h.lua().globals().set("URL", format!("http://127.0.0.1:{port}/")).unwrap();
    let (blocked, host, allowed_body, bypass): (String, String, String, String) = eval(
        &h,
        r#"
        local net = { allow = { "127.0.0.1" } }
        local a = mare.proc.run({ cmd = "curl", args = { "-s", "-f", URL }, sandbox = { network = net } })
        net.allow_local = true
        local b = mare.proc.run({ cmd = "curl", args = { "-s", "-f", URL }, sandbox = { network = net } })
        -- going around the proxy hits seatbelt itself
        local c = mare.proc.run({ cmd = "curl", args = { "-s", "-S", "--noproxy", "*", URL }, sandbox = { network = false } })
        return tostring(a.sandbox_denied), tostring(a.denial and a.denial.host), b.stdout,
            tostring(c.sandbox_denied) .. ":" .. tostring(c.denial and c.denial.host)
    "#,
    )
    .await;
    assert_eq!((blocked.as_str(), host.as_str()), ("network", "127.0.0.1"));
    assert_eq!(allowed_body, "ok");
    assert_eq!(bypass, "network:127.0.0.1");

    // explicit opt-out runs unsandboxed and reports nothing
    let (code, report): (i64, bool) =
        eval(&h, r#"local r = mare.proc.run({ cmd = "true", sandbox = { level = "full-access" } }) return r.code, r.sandbox == nil"#).await;
    assert!(code == 0 && report);
    h.shutdown().await;
}
