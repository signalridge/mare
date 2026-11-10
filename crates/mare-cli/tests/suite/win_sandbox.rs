//! Windows sandbox, default tier (SPEC §2.2 / §5.9): a confined command can write inside the
//! workspace and its private temp directory but not elsewhere in the user's profile; PowerShell
//! pipelines work under the restricted token (default DACL); a restricted network isn't controlled
//! there, so the permissions plugin accepts it by default and reports `partial` / PARTIAL.
//!
//! Needs real Windows — Wine does not enforce restricted tokens or ACLs — so it runs on the
//! `windows-latest` CI job (or locally with MARE_WIN_SANDBOX_TEST=1 on Windows).
#![cfg(windows)]

use crate::common::*;

#[tokio::test]
async fn default_tier_confines_writes_runs_powershell_and_bridges_conpty() {
    if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
        eprintln!("skipped: set MARE_WIN_SANDBOX_TEST=1 to run on a local Windows machine");
        return;
    }
    local(inner()).await
}

async fn inner() {
    // the runner is the mare binary itself (`mare __sandbox-exec …`)
    let mut env = TestEnv::new().await;
    env.set_var("MARE_SANDBOX_HELPER", mare_bin());
    let cwd = env.cwd.clone();
    // outside the workspace, normally writable by the user
    let outside = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap())
        .join(format!("mare-sbx-outside-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&outside);
    let h = env.host().build().await;
    h.lua().globals().set("CWD", cwd.to_string_lossy().to_string()).unwrap();
    h.lua().globals().set("OUTSIDE", outside.to_string_lossy().to_string()).unwrap();
    let (mech, enforcement, inside_code, outside_code, temp_code, ps_out, failed): (
        String,
        String,
        i64,
        i64,
        i64,
        String,
        Option<String>,
    ) = eval(
        &h,
        r#"
        local function run(args)
            return mare.proc.run({ cmd = "cmd.exe", args = args, cwd = CWD, sandbox = { level = "workspace-write", network = true }, timeout_ms = 60000 })
        end
        local inside = run({ "/c", "echo in> inside.txt" })
        local outside = run({ "/c", "echo out> " .. OUTSIDE })
        local temp = run({ "/c", "echo t> %TEMP%\\t.txt && type %TEMP%\\t.txt" })
        local ps = mare.proc.run({
            cmd = "powershell.exe",
            args = { "-NoProfile", "-NonInteractive", "-Command", "1..3 | ForEach-Object { $_ * 2 } | Out-String" },
            cwd = CWD, sandbox = { level = "workspace-write", network = true }, timeout_ms = 120000,
        })
        return inside.sandbox.mechanism, inside.sandbox.enforcement, inside.code, outside.code, temp.code,
            ps.stdout, inside.sandbox_failed or outside.sandbox_failed or ps.sandbox_failed
    "#,
    )
    .await;
    assert_eq!(failed, None, "the sandbox failed to start");
    assert_eq!(mech, "windows-acl");
    // open network + writes: everything this policy requires is enforced by the default tier
    assert_eq!(enforcement, "full", "writes are enforced; nothing else was required");
    assert_eq!(inside_code, 0, "a write inside the workspace must succeed");
    assert!(cwd.join("inside.txt").exists());
    assert_ne!(outside_code, 0, "a write outside the workspace must fail");
    assert!(!outside.exists(), "the confined command wrote outside the workspace: {}", outside.display());
    assert_eq!(temp_code, 0, "the private temp directory must be writable");
    assert!(ps_out.contains('6'), "PowerShell pipeline under the restricted token: {ps_out:?}");

    // a terminal under the policy: the runner owns the ConPTY and bridges it (SPEC §2.2) —
    // output comes back, input reaches the program, and writes stay confined
    let pty_outside = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap())
        .join(format!("mare-sbx-pty-outside-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&pty_outside);
    h.lua().globals().set("PTY_OUTSIDE", pty_outside.to_string_lossy().to_string()).unwrap();
    let (seen, mech): (String, String) = eval(
        &h,
        r#"
        local p = mare.pty.spawn({ cmd = "cmd.exe", cols = 100, rows = 30, sandbox = { level = "workspace-write", network = true } })
        p:resize(120, 40)
        p:write("echo ok> in-pty.txt\r\n")
        p:write("echo x> " .. PTY_OUTSIDE .. "\r\n")
        p:write("echo pty-done\r\n")
        p:write("exit\r\n")
        local seen = ""
        while true do
            local chunk = p:read()
            if not chunk then break end
            seen = seen .. chunk
        end
        return seen, p:sandbox().mechanism
    "#,
    )
    .await;
    assert_eq!(mech, "windows-acl");
    assert!(seen.contains("pty-done"), "no output bridged back from the ConPTY: {seen:?}");
    assert!(cwd.join("in-pty.txt").exists(), "input didn't reach the confined program: {seen:?}");
    assert!(!pty_outside.exists(), "the confined terminal wrote outside the workspace: {seen:?}");
    h.shutdown().await;
}

#[tokio::test]
async fn default_tier_runs_restricted_network_as_partial_via_permissions() {
    if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
        eprintln!("skipped: set MARE_WIN_SANDBOX_TEST=1 to run on a local Windows machine");
        return;
    }
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_HELPER", mare_bin());
        let mut b = env.host().no_session().config(serde_json::json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        let mech: String = eval(&h, "return mare.proc.sandbox.capabilities().mechanism").await;
        if mech != "windows-acl" {
            // the enhanced tier is set up on this machine: the network is controlled (full)
            return h.shutdown().await;
        }
        expose(&h);
        global(&h, "P", h.service_table("permissions").unwrap());
        let (code, enforcement, label): (i64, String, String) = eval(
            &h,
            r#"local label
               C:on("permission/changed", function(ev) label = ev.label end)
               P:set(nil, "read-only")
               local r = mare.proc.run({ cmd = "cmd.exe", args = { "/c", "exit 0" }, sandbox = "current", timeout_ms = 60000 })
               return r.code, r.sandbox.enforcement, tostring(label)"#,
        )
        .await;
        assert_eq!((code, enforcement.as_str(), label.as_str()), (0, "partial", "PARTIAL"));
        h.shutdown().await;
    })
    .await
}

/// A project under %TEMP% (an extracted archive, a temp clone) with the default permissions:
/// untrusted, so the read-only preset; an approved write runs with the workspace as its extra
/// writable root and the file lands. Every such write failed with SANDBOX_INVALID_ROOT while
/// the root check compared std's `\\?\C:\…` canonical form with the plain path (CI run
/// 42565812901). The bash variant (a `write:` scope for a second directory) is the next test.
#[tokio::test]
async fn an_approved_write_lands_in_a_project_under_temp() {
    if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
        eprintln!("skipped: set MARE_WIN_SANDBOX_TEST=1 to run on a local Windows machine");
        return;
    }
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_HELPER", mare_bin());
        let temp = dunce::canonicalize(std::env::temp_dir()).unwrap();
        assert!(env.cwd.starts_with(&temp), "{} is not under %TEMP% ({})", env.cwd.display(), temp.display());
        let cwd = env.cwd.clone();
        let h = env
            .host()
            .no_session()
            .config(serde_json::json!({ "plugins": { "permissions": { "enabled": true } } }))
            .build()
            .await;
        expose(&h);
        let (content, asks): (String, i64) = eval(
            &h,
            r#"local asks = 0
               local r = T:execute(nil, { id = "1", name = "write", arguments = { path = "a.txt", content = "A" } }, {
                 approve = function() asks = asks + 1 return { decision = "allow", source = "user" } end,
               })
               return tostring(r.content), asks"#,
        )
        .await;
        assert_eq!(asks, 1, "a write under the untrusted default preset asks once: {content}");
        assert_eq!(std::fs::read_to_string(cwd.join("a.txt")).ok().as_deref(), Some("A"), "{content}");
        assert!(!content.contains("SANDBOX_"), "{content}");
        h.shutdown().await;
    })
    .await
}

/// Part two of the test above: a trusted project (`auto`) approving a `write:` scope for a second
/// directory under %TEMP% goes through the same root check. Known failure: the bash tool runs
/// Git Bash, whose MSYS runtime can't initialise under the write-restricted token (`couldn't
/// create signal pipe, Win32 error 5`, exit 0xC0000142 — CI run 42570238867); until that's
/// solved the tool reports SANDBOX_MSYS_UNSUPPORTED (see
/// `git_bash_under_the_sandbox_works_or_reports_msys_unsupported`).
#[tokio::test]
#[ignore = "known: MSYS under the Windows sandbox, see WIN-MSYS investigation (openai/codex#15016)"]
async fn an_approved_bash_write_lands_in_a_second_directory_under_temp() {
    if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
        eprintln!("skipped: set MARE_WIN_SANDBOX_TEST=1 to run on a local Windows machine");
        return;
    }
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_HELPER", mare_bin());
        // trusted (`auto`): a command asking for a second directory under %TEMP%
        let other = tempfile::tempdir().unwrap();
        let other = dunce::canonicalize(other.path()).unwrap();
        let mut b =
            env.host().no_session().config(serde_json::json!({ "plugins": { "permissions": { "enabled": true } } }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "OTHER", other.to_string_lossy().to_string());
        let (content, asks): (String, i64) = eval(
            &h,
            r#"local asks = 0
               local r = T:execute(nil, { id = "2", name = "bash", arguments = {
                 command = 'echo B> "' .. OTHER:gsub("\\", "/") .. '/b.txt"',
                 sandbox_permissions = "write:" .. OTHER,
                 justification = "test: write the second directory",
               } }, {
                 approve = function() asks = asks + 1 return { decision = "allow", source = "user" } end,
               })
               return tostring(r.content), asks"#,
        )
        .await;
        assert_eq!(asks, 1, "{content}");
        assert!(!content.contains("SANDBOX_"), "{content}");
        assert_eq!(
            std::fs::read_to_string(other.join("b.txt")).ok().map(|s| s.trim().to_string()).as_deref(),
            Some("B"),
            "{content}"
        );
        h.shutdown().await;
    })
    .await
}

/// SPEC §3.6 (2026-11-09): a workspace that contains %TEMP% (mare started in the home folder,
/// at `C:\` or in %TEMP%) is not refused; the private temp directory (`%TEMP%\mare-sbx\…`) uses
/// the workspace's own write access, and `/permission caps` and the sandbox report say the temp
/// directory is not separately isolated. Here TEMP/TMP point inside the workspace.
#[tokio::test]
async fn an_approved_write_lands_in_a_workspace_containing_temp() {
    if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
        eprintln!("skipped: set MARE_WIN_SANDBOX_TEST=1 to run on a local Windows machine");
        return;
    }
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_HELPER", mare_bin());
        let cwd = env.cwd.clone();
        let temp = cwd.join("tmp");
        std::fs::create_dir_all(&temp).unwrap();
        env.set_var("TMP", &temp);
        env.set_var("TEMP", &temp);
        // the private temp directory is chosen once per process (nextest: one process per test)
        let private = mare_binding::winsandbox::session_temp_dir().unwrap();
        assert!(private.starts_with(&temp), "{} is not under TEMP={}", private.display(), temp.display());
        assert!(matches!(
            mare_binding::winsandbox::session_temp_grant(std::slice::from_ref(&cwd)),
            Ok(mare_binding::winsandbox::TempGrant::Shared(_))
        ));

        let h =
            env.host().no_session().config(serde_json::json!({ "plugins": { "permissions": { "enabled": true } } })).build().await;
        expose(&h);
        exec(&h, r#"N = {}; mare.ui.notify = function(t) N[#N + 1] = tostring(t) end"#).await;
        // untrusted: the read-only preset; the approved write runs with the workspace writable
        let (content, asks): (String, i64) = eval(
            &h,
            r#"local asks = 0
               local r = T:execute(nil, { id = "1", name = "write", arguments = { path = "a.txt", content = "A" } }, {
                 approve = function() asks = asks + 1 return { decision = "allow", source = "user" } end,
               })
               return tostring(r.content), asks"#,
        )
        .await;
        assert_eq!(asks, 1, "a write under the untrusted default preset asks once: {content}");
        assert!(!content.contains("SANDBOX_") && !content.contains("overlap"), "{content}");
        assert_eq!(std::fs::read_to_string(cwd.join("a.txt")).ok().as_deref(), Some("A"), "{content}");

        // a confined command writes its private temp directory through the workspace's grant,
        // and the report says the temp directory is not separately isolated
        let (code, note, failed): (i64, String, Option<String>) = eval(
            &h,
            r#"local r = mare.proc.run({ cmd = "cmd.exe", args = { "/c", "echo t> %TEMP%\\t.txt && type %TEMP%\\t.txt" },
                 cwd = mare.cwd, sandbox = { level = "workspace-write", network = true }, timeout_ms = 60000 })
               return r.code, tostring(r.sandbox and r.sandbox.temp), r.sandbox_failed"#,
        )
        .await;
        assert_eq!(failed, None, "the sandbox failed to start");
        assert_eq!(code, 0, "the private temp directory must be writable");
        assert!(private.join("t.txt").exists(), "the command's TEMP is the private temp directory");
        assert!(note.contains("temp directory not separately isolated"), "{note}");

        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"CM:run(nil, "/permission caps")"#).await;
        let shown: String = eval(&h, "return table.concat(N, '\\n')").await;
        assert!(shown.contains("temp directory not separately isolated"), "{shown}");
        h.shutdown().await;
    })
    .await
}

/// The bash tool (Git Bash) under the default tier: either it runs, or — while MSYS can't start
/// under the write-restricted token (openai/codex#15016) — the result is the coded
/// SANDBOX_MSYS_UNSUPPORTED naming the way out, never the raw runtime crash.
#[tokio::test]
async fn git_bash_under_the_sandbox_works_or_reports_msys_unsupported() {
    if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
        eprintln!("skipped: set MARE_WIN_SANDBOX_TEST=1 to run on a local Windows machine");
        return;
    }
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_HELPER", mare_bin());
        let mut b =
            env.host().no_session().config(serde_json::json!({ "plugins": { "permissions": { "enabled": true } } }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        let (content, is_error, code): (String, bool, Option<String>) = eval(
            &h,
            r#"local r = T:execute(nil, { id = "1", name = "bash", arguments = { command = "echo msys-ok" } }, {
                 approve = function() return { decision = "allow", source = "user" } end,
               })
               return tostring(r.content), r.is_error == true, r.error_code"#,
        )
        .await;
        if is_error {
            assert!(content.starts_with("SANDBOX_MSYS_UNSUPPORTED: "), "{content}");
            assert_eq!(code.as_deref(), Some("sandbox_msys_unsupported"));
            assert!(content.contains("powershell"), "{content}");
        } else {
            assert!(content.contains("msys-ok"), "{content}");
        }
        assert!(!content.contains("fatal error"), "the raw MSYS crash reached the model: {content}");
        h.shutdown().await;
    })
    .await
}
