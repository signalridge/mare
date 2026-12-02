//! Windows sandbox, default tier: a confined command can write inside the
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
    env.set_var("MARE_SANDBOX_HELPER", sandbox_helper_bin());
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
            return mare.proc.run({ cmd = "cmd.exe", args = args, cwd = CWD, sandbox = { level = "workspace-write", network = true, accept_partial = { "fs_protect" } }, timeout_ms = 60000 })
        end
        local inside = run({ "/c", "echo in> inside.txt" })
        local outside = run({ "/c", "echo out> " .. OUTSIDE })
        local temp = run({ "/c", "echo t> %TEMP%\\t.txt && type %TEMP%\\t.txt" })
        local ps = mare.proc.run({
            cmd = "powershell.exe",
            args = { "-NoProfile", "-NonInteractive", "-Command", "1..3 | ForEach-Object { $_ * 2 } | Out-String" },
            cwd = CWD, sandbox = { level = "workspace-write", network = true, accept_partial = { "fs_protect" } }, timeout_ms = 120000,
        })
        assert(table.concat(inside.sandbox.enforced, ","):find("fs_write", 1, true))
        assert(table.concat(inside.sandbox.unavailable, ","):find("fs_protect", 1, true))
        return inside.sandbox.mechanism, inside.sandbox.enforcement, inside.code, outside.code, temp.code,
            ps.stdout, inside.sandbox_failed or outside.sandbox_failed or ps.sandbox_failed
    "#,
    )
    .await;
    assert_eq!(failed, None, "the sandbox failed to start");
    assert_eq!(mech, "windows-acl");
    // File writes are confined; metadata protection is the explicitly accepted default-tier gap.
    assert_eq!(enforcement, "partial", "the metadata protection gap must remain visible");
    assert_eq!(inside_code, 0, "a write inside the workspace must succeed");
    assert!(cwd.join("inside.txt").exists());
    assert_ne!(outside_code, 0, "a write outside the workspace must fail");
    assert!(!outside.exists(), "the confined command wrote outside the workspace: {}", outside.display());
    assert_eq!(temp_code, 0, "the private temp directory must be writable");
    assert!(ps_out.contains('6'), "PowerShell pipeline under the restricted token: {ps_out:?}");

    // a terminal under the policy: the runner owns the ConPTY and bridges it —
    // output comes back, input reaches the program, and writes stay confined
    let pty_outside = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap())
        .join(format!("mare-sbx-pty-outside-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&pty_outside);
    h.lua().globals().set("PTY_OUTSIDE", pty_outside.to_string_lossy().to_string()).unwrap();
    let (seen, mech): (String, String) = eval(
        &h,
        r#"
        local p = mare.pty.spawn({ cmd = "cmd.exe", cols = 100, rows = 30, sandbox = { level = "workspace-write", network = true, accept_partial = { "fs_protect" } } })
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

/// A Microsoft Store / MSIX PowerShell (`%LOCALAPPDATA%\Microsoft\WindowsApps\pwsh.exe`) is an App
/// execution alias, which the default tier's restricted token cannot activate: the default confined
/// shell selection must resolve an unpackaged PowerShell from PATH and run it, and a launch that is
/// handed the alias directly must be rewritten to the unpackaged one (issue #299). The
/// default-selection half runs on every default-tier Windows host; the alias half needs the Store
/// build installed (`%LOCALAPPDATA%\Microsoft\WindowsApps\pwsh.exe`).
#[tokio::test]
async fn store_powershell_alias_falls_back_under_the_default_tier() {
    if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
        eprintln!("skipped: set MARE_WIN_SANDBOX_TEST=1 to run on a local Windows machine");
        return;
    }
    let alias = std::env::var_os("LOCALAPPDATA")
        .map(|dir| std::path::PathBuf::from(dir).join(r"Microsoft\WindowsApps\pwsh.exe"))
        .filter(|alias| std::fs::symlink_metadata(alias).is_ok());
    if alias.is_none() {
        eprintln!(
            "note: no Store pwsh alias at %LOCALAPPDATA%\\Microsoft\\WindowsApps\\pwsh.exe; \
                   checking the default selection only"
        );
    }
    local(async move {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_HELPER", sandbox_helper_bin());
        let mut b = env.host().no_session().config(serde_json::json!({
            "plugins": { "permissions": { "enabled": true, "preset": "read-only" } }
        }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        let mech: String = eval(&h, "return mare.proc.sandbox.capabilities().mechanism").await;
        if mech != "windows-acl" {
            eprintln!("skipped: the default tier is not the active mechanism ({mech})");
            return h.shutdown().await;
        }
        // the default confined shell, resolved through PATH: never a Store/MSIX alias, and it runs
        let (chosen, code, out, run_mech, failed): (String, i64, String, String, Option<String>) = eval(
            &h,
            r#"
            local sh = assert(mare.proc.shell({ model = true }), "no confined shell")
            local r = mare.proc.run({
                cmd = sh.path,
                args = { "-NoProfile", "-NonInteractive", "-Command", "Write-Output chosen-ok" },
                sandbox = { level = "workspace-write", network = true, accept_partial = { "fs_protect" } },
                timeout_ms = 120000,
            })
            return sh.path, r.code, r.stdout, r.sandbox and r.sandbox.mechanism or "", r.sandbox_failed
        "#,
        )
        .await;
        assert!(
            !chosen.to_ascii_lowercase().contains(r"\windowsapps\"),
            "the default confined shell is a Store/MSIX alias: {chosen}"
        );
        assert_eq!(run_mech, "windows-acl", "the chosen shell must run under the default tier");
        assert_eq!(failed, None, "the sandbox failed to start the chosen shell: {out}");
        assert_eq!(code, 0, "the chosen default shell did not run: {out}");
        assert!(out.contains("chosen-ok"), "unexpected output: {out:?}");
        // a caller that passes the Store alias directly is rewritten to the unpackaged PowerShell
        if let Some(alias) = alias {
            h.lua().globals().set("STORE_PWSH", alias.to_string_lossy().to_string()).unwrap();
            let (code, out, run_mech, failed): (i64, String, String, Option<String>) = eval(
                &h,
                r#"
                local r = mare.proc.run({
                    cmd = STORE_PWSH,
                    args = { "-NoProfile", "-NonInteractive", "-Command", "Write-Output store-pwsh-ok" },
                    sandbox = { level = "workspace-write", network = true, accept_partial = { "fs_protect" } },
                    timeout_ms = 120000,
                })
                return r.code, r.stdout, r.sandbox and r.sandbox.mechanism or "", r.sandbox_failed
            "#,
            )
            .await;
            assert_eq!(run_mech, "windows-acl");
            assert_eq!(failed, None, "the sandbox failed to start the fallback: {out}");
            assert_eq!(code, 0, "the confined Store alias did not fall back to an unpackaged PowerShell: {out}");
            assert!(out.contains("store-pwsh-ok"), "unexpected output: {out:?}");
        }
        h.shutdown().await;
    })
    .await;
}

/// The same session, an approved unconfined PowerShell call must run the configured build, not
/// the confined fallback: the selection follows the call's own sandbox policy, not the session's
/// (issue #299). Ignored by default: it is the permission-policy contrast acceptance, needs two
/// distinct PowerShell images (Store and unpackaged) and the default tier, and must not be reported
/// as passed on a host without them. Run it on the #299 repro host with `--run-ignored all`.
#[ignore = "acceptance: needs two distinct PowerShell images (Store + unpackaged) and the default tier; run with --run-ignored all"]
#[tokio::test]
async fn unconfined_powershell_call_keeps_the_configured_build() {
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_HELPER", sandbox_helper_bin());
        let mut b = env.host().no_session().config(serde_json::json!({
            "plugins": { "permissions": { "enabled": true, "preset": "read-only" } }
        }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        let mech: String = eval(&h, "return mare.proc.sandbox.capabilities().mechanism").await;
        assert_eq!(mech, "windows-acl", "this acceptance requires the default tier");
        expose(&h);
        let (expected, direct_code, fallback, fallback_code): (String, i64, String, i64) = eval(
            &h,
            r#"
            local probe = "[System.Diagnostics.Process]::GetCurrentProcess().MainModule.FileName"
            local function image(path)
                local r = mare.proc.run({ cmd = path, args = {
                    "-NoProfile", "-NonInteractive", "-Command", probe,
                }, timeout_ms = 120000 })
                return tostring(r.stdout or ""), r.code
            end
            local configured = assert(mare.proc.powershell())
            local confined = assert(mare.proc.shell({ model = true, powershell = true }))
            local expected, direct_code = image(configured.path)
            local fallback, fallback_code = image(confined.path)
            return expected, direct_code, fallback, fallback_code
        "#,
        )
        .await;
        let norm = |p: &str| p.trim().trim_start_matches(r"\\?\").to_ascii_lowercase();
        assert_eq!(direct_code, 0, "the configured PowerShell must run unconfined: {expected}");
        let expected = norm(&expected);
        assert!(!expected.is_empty(), "the configured PowerShell did not report its image path");
        assert_eq!(fallback_code, 0, "the confined fallback must run unconfined: {fallback}");
        let fallback = norm(&fallback);
        assert!(!fallback.is_empty(), "the confined fallback did not report its image path");
        assert_ne!(
            expected, fallback,
            "this acceptance needs two distinct PowerShell images (Store and unpackaged); run it on the #299 repro host"
        );
        let (is_error, tool_code, content): (bool, i64, String) = eval(
            &h,
            r#"
            local probe = "[System.Diagnostics.Process]::GetCurrentProcess().MainModule.FileName"
            local r = T:execute({ id = "ps-all", name = "powershell", arguments = {
                command = probe,
                sandbox_permissions = "all",
                justification = "issue 299 unconfined contrast",
            } }, { approve = function() return { decision = "allow", source = "user" } end })
            return r.is_error == true, r.details and r.details.code or -1, tostring(r.content)
        "#,
        )
        .await;
        assert!(!is_error, "an approved unconfined call must run the configured PowerShell: {content}");
        assert_eq!(tool_code, 0, "the unconfined call must complete successfully: {content}");
        let actual = norm(&content);
        assert_eq!(actual, expected, "the unconfined call did not run the configured executable");
        assert_ne!(actual, fallback, "the unconfined call ran the confined fallback: {actual}");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn default_tier_runs_restricted_network_as_partial_via_permissions() {
    if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
        eprintln!("skipped: set MARE_WIN_SANDBOX_TEST=1 to run on a local Windows machine");
        return;
    }
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_HELPER", sandbox_helper_bin());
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
               C.cordis:on("permission/changed", function(ev) label = ev.label end)
               P:set("read-only")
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
        env.set_var("MARE_SANDBOX_HELPER", sandbox_helper_bin());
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
               local r = T:execute({ id = "1", name = "write", arguments = { path = "a.txt", content = "A" } }, {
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
/// directory under %TEMP% goes through the same root check. Not runnable under the default tier:
/// the bash tool runs Git Bash, whose MSYS runtime can't initialise under the write-restricted
/// token (`couldn't create signal pipe, Win32 error 5`, exit 0xC0000142 — CI run 42570238867);
/// by design the tool reports SANDBOX_MSYS_UNSUPPORTED there (see
/// `git_bash_under_the_sandbox_works_or_reports_msys_unsupported`) and Git Bash needs the
/// enhanced tier (`enhanced_tier_runs_git_bash_and_keeps_its_own_files_read_only`).
#[tokio::test]
#[ignore = "by design: no Git Bash under the default Windows tier"]
async fn an_approved_bash_write_lands_in_a_second_directory_under_temp() {
    if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
        eprintln!("skipped: set MARE_WIN_SANDBOX_TEST=1 to run on a local Windows machine");
        return;
    }
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_HELPER", sandbox_helper_bin());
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
               local r = T:execute({ id = "2", name = "bash", arguments = {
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

/// (2026-11-09): a workspace that contains %TEMP% (mare started in the home folder,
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
        env.set_var("MARE_SANDBOX_HELPER", sandbox_helper_bin());
        let cwd = env.cwd.clone();
        let temp = cwd.join("tmp");
        std::fs::create_dir_all(&temp).unwrap();
        env.set_var("TMP", &temp);
        env.set_var("TEMP", &temp);
        // the private temp directory follows the active %TEMP%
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
               local r = T:execute({ id = "1", name = "write", arguments = { path = "a.txt", content = "A" } }, {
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
                 cwd = mare.cwd, sandbox = { level = "workspace-write", network = true, accept_partial = { "fs_protect" } }, timeout_ms = 60000 })
               assert(r.sandbox.enforcement == "partial")
               assert(table.concat(r.sandbox.enforced, ","):find("fs_write", 1, true))
               assert(table.concat(r.sandbox.unavailable, ","):find("fs_protect", 1, true))
               return r.code, tostring(r.sandbox and r.sandbox.temp), r.sandbox_failed"#,
        )
        .await;
        assert_eq!(failed, None, "the sandbox failed to start");
        assert_eq!(code, 0, "the private temp directory must be writable");
        assert!(private.join("t.txt").exists(), "the command's TEMP is the private temp directory");
        assert!(note.contains("temp directory not separately isolated"), "{note}");

        global(&h, "CM", h.service_table("commands").unwrap());
        exec(&h, r#"CM:run("/permission caps")"#).await;
        let shown: String = eval(&h, "return table.concat(N, '\\n')").await;
        assert!(shown.contains("temp directory not separately isolated"), "{shown}");
        h.shutdown().await;
    })
    .await
}

/// The bash tool (Git Bash) under the default tier: MSYS can't start under the write-restricted
/// token, so the result is the coded SANDBOX_MSYS_UNSUPPORTED
/// naming the ways out, never the raw runtime crash; the shell model commands default to is
/// PowerShell there, and Git Bash again without the sandbox. (The enhanced tier runs Git Bash:
/// `enhanced_tier_runs_git_bash_and_keeps_its_own_files_read_only`.)
#[tokio::test]
async fn git_bash_under_the_sandbox_works_or_reports_msys_unsupported() {
    if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
        eprintln!("skipped: set MARE_WIN_SANDBOX_TEST=1 to run on a local Windows machine");
        return;
    }
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_HELPER", sandbox_helper_bin());
        let mut b =
            env.host().no_session().config(serde_json::json!({ "plugins": { "permissions": { "enabled": true } } }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        let (content, is_error, code): (String, bool, Option<String>) = eval(
            &h,
            r#"local r = T:execute({ id = "1", name = "bash", arguments = { command = "echo msys-ok" } }, {
                 approve = function() return { decision = "allow", source = "user" } end,
               })
               return tostring(r.content), r.is_error == true, r.error_code"#,
        )
        .await;
        let mech: String = eval(&h, "return mare.proc.sandbox.capabilities().mechanism").await;
        if mech == "windows-acl" {
            assert!(is_error, "Git Bash started under the default tier: {content}");
        }
        if is_error {
            assert!(content.starts_with("SANDBOX_MSYS_UNSUPPORTED: "), "{content}");
            assert_eq!(code.as_deref(), Some("sandbox_msys_unsupported"));
            assert!(content.contains("powershell") && content.contains("mare sandbox setup"), "{content}");
        } else {
            assert!(content.contains("msys-ok"), "{content}");
        }
        assert!(!content.contains("fatal error"), "the raw MSYS crash reached the model: {content}");

        // the default shell for model commands: PowerShell inside the default tier, Git Bash
        // outside the sandbox
        global(&h, "P", h.service_table("permissions").unwrap());
        let (sandboxed, blocked, unsandboxed): (String, bool, String) = eval(
            &h,
            r#"local a = T:shell()
               P:set("full-access")
               local b = T:shell()
               return a.kind, a.msys_blocked == true, b.kind"#,
        )
        .await;
        if mech == "windows-acl" {
            assert_eq!((sandboxed.as_str(), blocked), ("powershell", true));
        } else {
            assert_eq!(sandboxed, "bash");
        }
        assert_eq!(unsandboxed, "bash", "outside the sandbox Git Bash is the default again");
        h.shutdown().await;
    })
    .await
}

/// enhanced tier (needs `mare sandbox setup`; CI measures its station and
/// requires either genuine enhanced execution or the explicit unsupported-station diagnosis): the inner runner adds the sandbox account's own SID to the restricting
/// SIDs, so Git Bash starts — and the account still can't write `%ProgramData%\mare\sandbox`, its
/// `bin`, the helper, or the user's profile.
#[test]
fn enhanced_tier_runs_git_bash_and_keeps_its_own_files_read_only() {
    use mare_binding::{winsandbox, winsandbox_user as wsu};
    use std::process::Stdio;
    let _env_guard = lock_env_blocking();
    let required = std::env::var_os("MARE_REQUIRE_ENHANCED_SANDBOX").is_some();
    let unavailable_station = std::env::var("MARE_EXPECT_ENHANCED_UNAVAILABLE").ok();
    let dir = wsu::sandbox_dir();
    let state = match wsu::SetupState::load(&dir) {
        Ok(Some(s)) if s.version == wsu::SETUP_VERSION => s,
        _ => {
            assert!(
                !required && unavailable_station.is_none(),
                "enhanced CI requires current setup; run `mare sandbox setup` first"
            );
            eprintln!("skipped: the enhanced tier is not set up (`mare sandbox setup`)");
            return;
        }
    };
    // what `mare doctor` checks: only SYSTEM and Administrators may write there
    wsu::win::check_lock(&state).expect("setup locks the sandbox directory, bin and helper");
    let guard = tempfile::tempdir().unwrap();
    let ws = dunce::canonicalize(guard.path()).unwrap();
    let temp = winsandbox::session_temp_dir().unwrap();
    let sids = winsandbox::prepare_grants(std::slice::from_ref(&ws), &temp).unwrap();
    wsu::win::grant_group(&state.group_sid, &[ws.clone(), temp.clone()], &[]).unwrap();
    // the chain commands take: the outer runner (real user) → the helper as mare-sbx-off
    let run_mode = |argv: &[&str], pty: Option<(u16, u16)>, readonly: bool, bulk_env: bool| -> (i32, String) {
        let ra = winsandbox::RunnerArgs {
            mode: if readonly { "read-only" } else { "workspace-write" }.into(),
            sids: if readonly { vec![winsandbox::readonly_capability_sid()] } else { sids.clone() },
            cwd: ws.clone(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            as_user: Some("offline".into()),
            account: None,
            pty,
        };
        let mut cmd = mare_cmd();
        cmd.env("MARE_IPC_ENV_TEST", "mare-env-世界");
        // Only the large-IPC payload test injects >64 KiB of env vars; PowerShell 5.1 `Add-Type`
        // (`csc.exe` via .NET `Process.Start`) rejects environment blocks over 65535 bytes.
        if bulk_env {
            cmd.envs((0..16).map(|index| (format!("MARE_IPC_BULK_{index}"), "x".repeat(4096))));
        }
        let o = cmd
            .arg(winsandbox::RUNNER_ARG)
            .args(ra.to_args())
            .env("TEMP", &temp)
            .env("TMP", &temp)
            .current_dir(&ws)
            .stdin(Stdio::null())
            .run_output();
        let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        (o.status.code().unwrap_or(-1), text)
    };
    let run_with_pty = |argv: &[&str], pty| run_mode(argv, pty, false, false);
    let run = |argv: &[&str]| run_with_pty(argv, None);
    // The enhanced helper cannot start in an SSH/service window station. Verify the
    // explicit pre-launch refusal for both transports; this does not exercise enhanced
    // confinement and must never satisfy the dedicated interactive-session CI step.
    let status = mare_cmd().args(["sandbox", "status", "--require-full"]).run_output();
    let status_text = format!("{}{}", String::from_utf8_lossy(&status.stdout), String::from_utf8_lossy(&status.stderr));
    // Run the production binary's gate: this test harness has a different executable hash.
    // A passed self-test still cannot satisfy --require-full while per-call network is partial.
    assert!(!status.status.success(), "partial network isolation satisfied --require-full: {status_text}");
    if status_text.contains("enhanced sandbox requires WinSta0; parent window station is ") {
        let why = status_text.as_str();
        if let Some(station) = &unavailable_station {
            assert!(why.contains(&format!("parent window station is {station};")), "{why}");
        }
        assert!(!status.status.success(), "unavailable enhanced tier reported success: {status_text}");
        assert!(status_text.contains("using the default tier (enforcement: partial)"), "{status_text}");
        let marker = ws.join("enhanced-must-not-run.txt");
        for pty in [None, Some((120, 40))] {
            let (code, out) = run_with_pty(&["cmd.exe", "/c", "echo ran> enhanced-must-not-run.txt"], pty);
            assert_ne!(code, 0, "enhanced runner ran in an unsupported station: {out}");
            assert!(out.contains("enhanced sandbox requires WinSta0; parent window station is "), "{out}");
            assert!(!marker.exists(), "payload ran despite unavailable tier: {out}");
        }
        assert!(!required, "enhanced CI requires an interactive WinSta0 session: {why}");
        eprintln!(
            "verified enhanced tier unavailable in this station: {why}; pipe/ConPTY confinement requires WinSta0"
        );
        return;
    }
    assert!(unavailable_station.is_none(), "expected unavailable tier on {unavailable_station:?}");
    assert!(status_text.contains("self-test: passed"), "production mare self-test failed: {status_text}");
    assert!(status_text.contains("enforcement: partial"), "{status_text}");
    std::fs::write(ws.join("readonly-input.txt"), "readonly-content").unwrap();
    for (index, pty) in [None, Some((120, 40))].into_iter().enumerate() {
        let (code, out) = run_mode(&["cmd.exe", "/c", "type readonly-input.txt"], pty, true, false);
        assert_eq!(code, 0, "enhanced read-only launch failed: {out}");
        assert!(out.contains("readonly-content"), "{out}");
        let marker = format!("readonly-must-not-write-{index}.txt");
        let command = format!("echo forbidden> {marker}");
        let (code, out) = run_mode(&["cmd.exe", "/c", &command], pty, true, false);
        assert_ne!(code, 0, "read-only payload wrote the workspace: {out}");
        assert!(!ws.join(marker).exists(), "read-only created a file: {out}");
    }
    // Query the actual confined process's desktop, twice across separate logins. This
    // exercises the complete outer runner → account runner → restricted child chain.
    let desktop_script = r#"
Add-Type -TypeDefinition @'
using System;
using System.Text;
using System.Runtime.InteropServices;
public class MareDesktop {
 [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
 [DllImport("user32.dll")] public static extern IntPtr GetThreadDesktop(uint thread);
 [DllImport("user32.dll")] public static extern IntPtr GetProcessWindowStation();
 [DllImport("user32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
 public static extern bool GetUserObjectInformation(IntPtr h, int index, StringBuilder value, uint size, out uint needed);
 public static string Name(IntPtr h) {
  var value = new StringBuilder(256); uint needed;
  if (!GetUserObjectInformation(h, 2, value, 512, out needed)) throw new Exception("desktop query failed");
  return value.ToString();
 }
}
'@
Write-Output ('MARE-DESKTOP=' + [MareDesktop]::Name([MareDesktop]::GetProcessWindowStation()) + '\' + [MareDesktop]::Name([MareDesktop]::GetThreadDesktop([MareDesktop]::GetCurrentThreadId())))
"#;
    let desktop_name = |pty| {
        let (code, out) = run_with_pty(
            &["powershell.exe", "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", desktop_script],
            pty,
        );
        assert_eq!(code, 0, "enhanced PowerShell launch failed: {out}");
        let name: String = out
            .split("MARE-DESKTOP=")
            .nth(1)
            .expect(&out)
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '\\')
            .collect();
        assert!(name.to_ascii_lowercase().starts_with("winsta0\\mare-sandbox-"), "{name}");
        name
    };
    // Exercise a real payload larger than CreateProcessWithLogonW's 1024-character limit.
    // The account-runner transport must carry it intact, including Unicode environment values.
    let expected = "mare-ipc-世界-".repeat(256);
    let long_script = format!(
        "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); Write-Output '{expected}'; Write-Output $env:MARE_IPC_ENV_TEST"
    );
    assert!(long_script.encode_utf16().count() > 1024);
    let (code, out) = run_mode(
        &["powershell.exe", "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", &long_script],
        None,
        false,
        true,
    );
    assert_eq!(code, 0, "enhanced long payload failed: {out}");
    assert!(out.contains(&expected), "long payload was truncated: {out}");
    assert!(out.contains("mare-env-世界"), "request environment was lost: {out}");

    let first = desktop_name(None);
    assert_ne!(first, desktop_name(None), "enhanced pipe commands reused a desktop");
    assert_ne!(first, desktop_name(Some((120, 40))), "enhanced ConPTY command reused a desktop");

    let fwd = |p: &std::path::Path| p.to_string_lossy().replace('\\', "/");
    let pid = std::process::id();
    let bash = std::path::PathBuf::from(std::env::var("ProgramFiles").unwrap()).join(r"Git\bin\bash.exe");
    let bash = bash.is_file().then(|| bash.to_string_lossy().into_owned());

    // Git Bash runs, writes the workspace, and still can't write the user's profile
    if let Some(bash) = &bash {
        let (code, out) = run(&[bash, "-c", "echo msys-ok; echo x > ws-bash.txt && echo ws-ok"]);
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("msys-ok") && out.contains("ws-ok"), "{out}");
        assert!(ws.join("ws-bash.txt").exists(), "{out}");
        let profile =
            std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap()).join(format!("mare-enh-{pid}.txt"));
        let (code, out) = run(&[bash, "-c", &format!("echo x > '{}'", fwd(&profile))]);
        let leaked = profile.exists();
        let _ = std::fs::remove_file(&profile);
        assert!(code != 0 && !leaked, "Git Bash wrote the user's profile: {out}");
    }

    // the sandbox directory and its bin: no new files, from cmd or from Git Bash
    for d in [dir.clone(), dir.join("bin")] {
        let f = d.join(format!("mare-enh-probe-{pid}.txt"));
        let (code, out) = run(&["cmd.exe", "/c", &format!("echo x> \"{}\"", f.display())]);
        let leaked = f.exists();
        let _ = std::fs::remove_file(&f);
        assert!(code != 0 && !leaked, "the sandbox account wrote {}: {out}", f.display());
        if let Some(bash) = &bash {
            let (code, out) = run(&[bash, "-c", &format!("echo x > '{}'", fwd(&f))]);
            let leaked = f.exists();
            let _ = std::fs::remove_file(&f);
            assert!(code != 0 && !leaked, "Git Bash wrote {}: {out}", f.display());
        }
    }

    // the helper: neither its DACL nor its bytes change
    let before = wsu::sha256_file(&state.helper).unwrap();
    let helper = state.helper.to_string_lossy().into_owned();
    let (code, out) = run(&["icacls.exe", &helper, "/grant", "*S-1-1-0:F"]);
    assert_ne!(code, 0, "the sandbox account changed the helper's DACL: {out}");
    if let Some(bash) = &bash {
        let (code, out) = run(&[bash, "-c", &format!("echo x >> '{}'", fwd(&state.helper))]);
        assert_ne!(code, 0, "Git Bash appended to the helper: {out}");
    }
    assert_eq!(wsu::sha256_file(&state.helper).unwrap(), before, "the helper changed");
    wsu::win::check_lock(&state).expect("still locked after the probes");
}

/// #259: a long one-shot script reaches PowerShell through the environment under the default
/// tier too — the sandbox's restricted-token launch carries the runner in argv and the script in
/// the environment, and the script runs whole.
#[tokio::test]
async fn a_long_powershell_script_runs_through_the_default_tier() {
    if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
        eprintln!("skipped: set MARE_WIN_SANDBOX_TEST=1 to run on a local Windows machine");
        return;
    }
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_HELPER", sandbox_helper_bin());
        let h = env
            .host()
            .builtins(&["jobs"])
            .config(serde_json::json!({ "plugins": { "tools": { "powershell": true } } }))
            .no_session()
            .build_exposed()
            .await;
        let script = format!("$p = '{}'; Write-Output $p.Length", "z".repeat(40_000));
        let (ok, content): (bool, String) = eval(
            &h,
            &format!(
                r#"
                local r = T:execute({{ id = "long-sbx", name = "powershell", arguments = {{ command = {script:?} }} }},
                    {{ sandbox = {{ level = "workspace-write", network = true, accept_partial = {{ "fs_protect" }} }} }})
                return r.is_error ~= true, tostring(r.content)
                "#,
                script = script
            ),
        )
        .await;
        assert!(ok, "the sandboxed long script must run: {content}");
        assert!(content.contains("40000"), "the whole script must run under the sandbox: {content}");
        h.shutdown().await;
    })
    .await
}

/// Regression test for #553: running multiple sandboxed tests in the same process (`cargo test`)
/// where an earlier test points `TEMP`/`TMP` at a temporary directory and deletes it on drop
/// must not leave `session_temp_dir()` pointing at the deleted directory.
#[tokio::test]
async fn sequential_sandbox_runs_with_changing_and_deleted_temp_succeed_in_one_process() {
    if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
        eprintln!("skipped: set MARE_WIN_SANDBOX_TEST=1 to run on a local Windows machine");
        return;
    }
    local(async {
        let (deleted_temp, deleted_private) = {
            let mut env1 = TestEnv::new().await;
            env1.set_var("MARE_SANDBOX_HELPER", sandbox_helper_bin());
            let temp1 = env1.cwd.join("tmp");
            std::fs::create_dir_all(&temp1).unwrap();
            env1.set_var("TMP", &temp1);
            env1.set_var("TEMP", &temp1);
            let private1 = mare_binding::winsandbox::session_temp_dir().unwrap();
            assert!(private1.starts_with(&temp1), "{} is not under TEMP={}", private1.display(), temp1.display());
            let h1 = env1.host().no_session().build().await;
            let (code, failed): (i64, Option<String>) = eval(
                &h1,
                r#"
                local r = mare.proc.run({ cmd = "cmd.exe", args = { "/c", "echo first> %TEMP%\\first.txt && type %TEMP%\\first.txt" },
                    cwd = mare.cwd, sandbox = { level = "workspace-write", network = true, accept_partial = { "fs_protect" } }, timeout_ms = 60000 })
                return r.code, r.sandbox_failed
                "#,
            )
            .await;
            assert_eq!(failed, None, "first sandboxed run failed to start");
            assert_eq!(code, 0, "first sandboxed run failed");
            assert!(private1.join("first.txt").exists());
            h1.shutdown().await;
            (temp1, private1)
        };
        assert!(!deleted_temp.exists(), "TestEnv drop must delete phase-1 TEMP");
        assert!(!deleted_private.exists(), "TestEnv drop must delete phase-1 private temp");

        let mut env2 = TestEnv::new().await;
        env2.set_var("MARE_SANDBOX_HELPER", sandbox_helper_bin());
        let private2 = mare_binding::winsandbox::session_temp_dir().unwrap();
        assert_ne!(private2, deleted_private);
        assert!(private2.is_dir(), "phase-2 session temp dir must exist: {}", private2.display());
        let h2 = env2.host().no_session().build().await;
        let (code, out, failed): (i64, String, Option<String>) = eval(
            &h2,
            r#"
            local r = mare.proc.run({ cmd = "cmd.exe", args = { "/c", "echo second> %TEMP%\\second.txt && type %TEMP%\\second.txt" },
                cwd = mare.cwd, sandbox = { level = "workspace-write", network = true, accept_partial = { "fs_protect" } }, timeout_ms = 60000 })
            return r.code, r.stdout or "", r.sandbox_failed
            "#,
        )
        .await;
        assert_eq!(failed, None, "second sandboxed run failed to start: {out}");
        assert_eq!(code, 0, "second sandboxed run failed: {out}");
        assert!(out.contains("second"), "unexpected output: {out:?}");
        assert!(private2.join("second.txt").exists());
        h2.shutdown().await;
    })
    .await;
}

/// Acceptance probe for #760 (`A-P1-28`): empty `write = {}` workspace-write sandboxes produce only
/// the shared session temp capability SID, so concurrent runs must keep `\\.\NUL` accessible after
/// an earlier sandbox exits (both `write = {}` vs `write = {}` and `write = {}` vs `{CWD}`).
#[tokio::test]
async fn concurrent_empty_write_sandboxes_keep_nul_device_accessible_after_first_exits() {
    if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
        eprintln!("skipped: set MARE_WIN_SANDBOX_TEST=1 to run on a local Windows machine");
        return;
    }
    local(async {
        let mut env = TestEnv::new().await;
        env.set_var("MARE_SANDBOX_HELPER", sandbox_helper_bin());
        let h = env.host().no_session().build().await;
        let cwd = env.cwd.clone();
        let temp_dir = mare_binding::winsandbox::session_temp_dir().unwrap();
        h.lua().globals().set("CWD", cwd.to_string_lossy().to_string()).unwrap();
        h.lua().globals().set("SESSION_TEMP", temp_dir.to_string_lossy().to_string()).unwrap();

        let (ok, detail): (bool, String) = eval(
            &h,
            r#"
            local function file_exists(path)
                local f = io.open(path, "r")
                if f then
                    f:close()
                    return true
                end
                return false
            end

            local function probe_pair(name, a_write, b_write)
                local ready_path = SESSION_TEMP .. "\\mare-nul-ready-" .. name
                local go_path = SESSION_TEMP .. "\\mare-nul-go-" .. name
                os.remove(ready_path)
                os.remove(go_path)
                local script_b = [[
$ErrorActionPreference = 'Stop'
$ready = $env:MARE_NUL_READY
$go = $env:MARE_NUL_GO
Set-Content -Path $ready -Value 'ready'
for ($i = 0; $i -lt 400; $i++) {
    if (Test-Path $go) { break }
    Start-Sleep -Milliseconds 50
}
if (-not (Test-Path $go)) {
    Write-Output 'TIMEOUT_WAIT_GO'
    exit 99
}
cmd.exe /d /c 'ver >nul'
$rc = $LASTEXITCODE
Write-Output ("B_NUL_RC=" + $rc)
exit $rc
]]
                local job_b = mare.proc.start({
                    cmd = "powershell.exe",
                    args = { "-NoProfile", "-NonInteractive", "-Command", script_b },
                    cwd = CWD,
                    env = { MARE_NUL_READY = ready_path, MARE_NUL_GO = go_path },
                    sandbox = { level = "workspace-write", write = b_write, network = true, accept_partial = { "fs_protect" } },
                })
                local deadline = mare.task.clock() + 30000
                while not file_exists(ready_path) do
                    if mare.task.clock() >= deadline then
                        pcall(job_b.stop, job_b, { grace_ms = 0 })
                        os.remove(ready_path)
                        os.remove(go_path)
                        return false, name .. " b never became ready"
                    end
                    mare.task.sleep(30)
                end

                -- Process A runs `cmd.exe /d /c 'ver >nul'` and exits while B stays alive.
                local res_a = mare.proc.run({
                    cmd = "powershell.exe",
                    args = { "-NoProfile", "-NonInteractive", "-Command", "cmd.exe /d /c 'ver >nul'; exit $LASTEXITCODE" },
                    cwd = CWD,
                    sandbox = { level = "workspace-write", write = a_write, network = true, accept_partial = { "fs_protect" } },
                    timeout_ms = 60000,
                })
                if res_a.sandbox_failed or res_a.code ~= 0 then
                    pcall(job_b.stop, job_b, { grace_ms = 0 })
                    os.remove(ready_path)
                    os.remove(go_path)
                    return false, name .. " process A failed: code=" .. tostring(res_a.code) .. " sbx=" .. tostring(res_a.sandbox_failed) .. " err=" .. tostring(res_a.stderr)
                end

                -- Trigger B after A has fully exited and dropped its NullDeviceGuard.
                local gf = assert(io.open(go_path, "w"))
                gf:write("go")
                gf:close()

                local st_b = job_b:wait({ timeout_ms = 60000 })
                local out_b = job_b:read({ max_bytes = 4096 })
                os.remove(ready_path)
                os.remove(go_path)
                if st_b.code ~= 0 or not (out_b.text or ""):find("B_NUL_RC=0", 1, true) then
                    return false, name .. " process B NUL open failed after A exited: code=" .. tostring(st_b.code) .. " out=" .. tostring(out_b.text)
                end
                return true, "ok"
            end

            local ok1, err1 = probe_pair("empty_vs_empty", {}, {})
            if not ok1 then return false, err1 end
            local ok2, err2 = probe_pair("empty_vs_cwd", {}, { CWD })
            if not ok2 then return false, err2 end
            return true, "ok"
            "#,
        )
        .await;
        assert!(ok, "{detail}");
        h.shutdown().await;
    })
    .await;
}
