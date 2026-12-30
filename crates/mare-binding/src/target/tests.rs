//! Unit tests for `mare.target`: lexical resolution, id/launch validation, localhost contract,
//! and exec-policy refusal for remote targets inside confined tool calls.

use mare_exec::protocol::PathClass;
use mlua::Lua;

use super::resolve::resolve_lexical;
use super::{install, valid_remote_id};

fn setup_lua() -> Lua {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    let cwd = std::env::current_dir().unwrap();
    crate::task::install(&lua, &mare).unwrap();
    crate::fs::install(&lua, &mare, cwd.clone()).unwrap();
    crate::proc::install(&lua, &mare, cwd.to_string_lossy().into_owned()).unwrap();
    crate::exec_ctx::install(&lua, &mare).unwrap();
    install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua
}

// Ported behaviour from kimi-code test/agent/tools/os/environmentGenerationGuard.test.ts:368.
#[test]
fn lexical_resolve_respects_target_path_class_regardless_of_host_os() {
    // POSIX rules
    assert_eq!(resolve_lexical(PathClass::Posix, "/a/./b/../c", "/work", Some("/home/me")), "/a/c");
    assert_eq!(resolve_lexical(PathClass::Posix, "~/x/./y/../z", "/work", Some("/home/me")), "/home/me/x/z");
    assert_eq!(resolve_lexical(PathClass::Posix, "~", "/work", Some("/home/me")), "/home/me");
    assert_eq!(
        resolve_lexical(PathClass::Posix, "sub/../file.rs", "/work/proj", Some("/home/me")),
        "/work/proj/file.rs"
    );
    assert_eq!(resolve_lexical(PathClass::Posix, "../../../../etc/hosts", "/a/b", None), "/etc/hosts");
    assert_eq!(resolve_lexical(PathClass::Posix, "/", "/work", None), "/");
    assert_eq!(resolve_lexical(PathClass::Posix, "///a//b/", "/work", None), "/a/b");
    assert_eq!(resolve_lexical(PathClass::Posix, "", "/work/proj", None), "/work/proj");
    // Windows rules
    assert_eq!(resolve_lexical(PathClass::Windows, r"C:\a\.\b\..\c", r"C:\work", Some(r"C:\Users\me")), r"C:\a\c");
    assert_eq!(
        resolve_lexical(PathClass::Windows, r"~\src\..\lib", r"C:\work", Some(r"C:\Users\me")),
        r"C:\Users\me\lib"
    );
    assert_eq!(resolve_lexical(PathClass::Windows, r"sub\file.rs", r"D:\proj", None), r"D:\proj\sub\file.rs");
    assert_eq!(resolve_lexical(PathClass::Windows, r"..\..\x", r"C:\a", None), r"C:\x");
    assert_eq!(resolve_lexical(PathClass::Windows, r"\\srv\share\dir\..\f", r"C:\work", None), r"\\srv\share\f");
    // Unknown home: keep `~` prefix normalized instead of joining under cwd.
    assert_eq!(resolve_lexical(PathClass::Posix, "~", "/work", None), "~");
    assert_eq!(resolve_lexical(PathClass::Posix, "~/x/./y/../z", "/work", None), "~/x/z");
    assert_eq!(resolve_lexical(PathClass::Posix, "~/../x", "/work", None), "~/x");
    assert_eq!(resolve_lexical(PathClass::Posix, "~/.", "/work", None), "~");
    assert_eq!(resolve_lexical(PathClass::Posix, "file.txt", "~/sub", None), "~/sub/file.txt");
    assert_eq!(resolve_lexical(PathClass::Windows, "~", r"C:\work", None), "~");
    assert_eq!(resolve_lexical(PathClass::Windows, r"~\a\.\b\..\c", r"C:\work", None), r"~\a\c");
    assert_eq!(resolve_lexical(PathClass::Windows, r"~\..", r"C:\work", None), "~");
    assert_eq!(resolve_lexical(PathClass::Windows, "file.txt", r"~\sub", None), r"~\sub\file.txt");
}

#[test]
fn remote_target_keeps_last_known_info_after_disconnect() {
    let launch = mare_exec::client::Launch {
        argv: vec!["false".into()],
        cwd: "/work".into(),
        sandbox: mare_exec::client::SandboxMode::Inherit,
        env: std::collections::BTreeMap::new(),
        base_env: Vec::new(),
        connect_timeout: mare_exec::client::Launch::DEFAULT_CONNECT_TIMEOUT,
    };
    let remote = super::RemoteTarget {
        handle: mare_exec::client::connect("keep-info", launch),
        cwd: "/work".into(),
        initial_class: PathClass::Posix,
        last_info: std::sync::Mutex::new(None),
        watchers: std::sync::Mutex::new(Vec::new()),
    };
    assert_eq!(remote.resolve_path("~/foo", None), "~/foo");
    remote.remember_info(&mare_exec::protocol::TargetInfo {
        os: "linux".into(),
        arch: "x86_64".into(),
        home: "/home/alice".into(),
        tmp_dir: "/tmp".into(),
        path_class: PathClass::Posix,
        shell: None,
        executor_version: "1.0.0".into(),
        protocol: 1,
        methods: Vec::new(),
        sandbox: serde_json::json!({}),
    });
    remote.close();
    assert!(remote.handle.info().is_none());
    assert_eq!(remote.resolve_path("~/foo", None), "/home/alice/foo");
}

#[test]
fn remote_id_validation_rejects_reserved_and_invalid_ids() {
    assert!(valid_remote_id("dev-box"));
    assert!(valid_remote_id("0"));
    assert!(valid_remote_id(&"a".repeat(64)));
    assert!(!valid_remote_id("local"));
    assert!(!valid_remote_id(""));
    assert!(!valid_remote_id("-leading"));
    assert!(!valid_remote_id("Dev-Box"));
    assert!(!valid_remote_id("dev_box"));
    assert!(!valid_remote_id(&"a".repeat(65)));
}

#[tokio::test(flavor = "current_thread")]
async fn localhost_exposes_mare_fs_and_proc_directly() {
    let lua = setup_lua();
    let ok: bool = lua
        .load(
            r#"
            local t = mare.target.localhost()
            assert(t:id() == "local")
            assert(t:is_local() == true)
            assert(t:generation() == "local")
            assert(t:epoch() == 0)
            assert(t.fs == mare.fs)
            assert(t.proc == mare.proc)
            local st, err = t:status()
            assert(st == "ready" and err == nil)
            local info = t:info()
            assert(info and info.protocol == 1 and info.os ~= "")
            local opened = t:open()
            assert(opened and opened.executor_version == info.executor_version)
            local off = t:on_status(function() end)
            off()
            t:close()
            return true
            "#,
        )
        .eval_async()
        .await
        .unwrap();
    assert!(ok);
}

#[tokio::test(flavor = "current_thread")]
async fn connect_validates_id_and_launch_fields() {
    let lua = setup_lua();
    let ok: bool = lua
        .load(
            r#"
            local cases = {
                { "local", { argv = { "sh" }, cwd = "/" } },
                { "Bad", { argv = { "sh" }, cwd = "/" } },
                { "dev-box", { argv = {}, cwd = "/" } },
                { "dev-box", { argv = { "sh" }, cwd = "" } },
                { "dev-box", { argv = { "sh" }, cwd = "/", sandbox = "bogus" } },
                { "dev-box", { argv = { "sh" }, cwd = "/", connect_timeout_ms = 0 } },
                { "dev-box", { argv = { "sh" }, cwd = "/", connect_timeout_ms = -5 } },
            }
            for i, c in ipairs(cases) do
                local ok = pcall(mare.target.connect, c[1], c[2])
                assert(not ok, "case #" .. i .. " should have failed")
            end
            return true
            "#,
        )
        .eval_async()
        .await
        .unwrap();
    assert!(ok);
}

#[tokio::test(flavor = "current_thread")]
async fn confined_exec_context_refuses_remote_fs_and_proc_ops() {
    let lua = setup_lua();
    let ok: bool = lua
        .load(
            r#"
            local t = mare.target.connect("dev-box", {
                argv = { "false" },
                cwd = "/work",
                connect_timeout_ms = 5000,
            })
            assert(t:status() == "idle")
            assert(t:epoch() == 0)
            assert(t:info() == nil)
            assert(#t:generation() == 64)

            local confined_ops = {
                function() return t.fs.stat("hello.txt") end,
                function() return t.fs.exists("hello.txt") end,
                function() return t.fs.list(".") end,
                function() return t.fs.read("hello.txt") end,
                function() return t.fs.read_window("hello.txt", { offset = 1, limit = 2 }) end,
                function() return t.fs.sniff("hello.txt") end,
                function() return t.fs.realpath("hello.txt") end,
                function() return t.fs.identity("hello.txt") end,
                function() return t.proc.which("sh") end,
                function() return t.proc.shell() end,
                function() return t.proc.run({ cmd = "sh", args = { "-c", "echo hi" } }) end,
            }
            for i, fn in ipairs(confined_ops) do
                local ok, err = pcall(mare.exec.run, { sandbox = { level = "read-only" } }, fn)
                assert(not ok, "confined op #" .. i .. " should have failed")
                local msg = tostring(err)
                assert(msg:find("SANDBOX_UNAVAILABLE", 1, true), "op #" .. i .. ": " .. msg)
                assert(msg:find("remote environment dev-box cannot be confined", 1, true), "op #" .. i .. ": " .. msg)
            end
            -- Pure lexical resolve still works inside a confined exec context.
            local resolved = mare.exec.run({ sandbox = { level = "read-only" } }, function()
                return t.fs.resolve("a/./b/../c")
            end)
            assert(resolved == "/work/a/c", resolved)

            t:close()
            assert((t:status()) == "closed")
            local info_closed, _, code_closed = t:open()
            assert(info_closed == nil and code_closed == "ENV_CLOSED", tostring(code_closed))
            return true
            "#,
        )
        .eval_async()
        .await
        .unwrap();
    assert!(ok);
}

#[tokio::test(flavor = "current_thread")]
async fn open_in_exec_context_with_deny_read_is_refused_without_launching() {
    let tmp = tempfile::tempdir().unwrap();
    let denied_dir = tmp.path().join("secret");
    std::fs::create_dir(&denied_dir).unwrap();
    let marker = tmp.path().join("launched");
    let lua = setup_lua();
    let globals = lua.globals();
    globals.set("TEST_DENY", denied_dir.to_string_lossy().into_owned()).unwrap();
    globals.set("TEST_MARKER", marker.to_string_lossy().into_owned()).unwrap();
    let ok: bool = lua
        .load(
            r#"
            local t = mare.target.connect("deny-open", {
                argv = { "sh", "-c", "echo x > " .. TEST_MARKER },
                cwd = "/",
                connect_timeout_ms = 5000,
            })
            local ok, err = pcall(
                mare.exec.run,
                { sandbox = { level = "workspace-write", deny_read = { TEST_DENY }, accept_partial = { "fs_deny_read" } } },
                function() return t:open() end
            )
            assert(not ok, "t:open() must fail under deny_read")
            local msg = tostring(err)
            assert(msg:find("mare.Target:open cannot be safely confined with deny_read", 1, true), "unexpected error: " .. msg)
            t:close()
            return true
            "#,
        )
        .eval_async()
        .await
        .unwrap();
    assert!(ok);
    assert!(!marker.exists(), "launcher must not have started under deny_read");
}
