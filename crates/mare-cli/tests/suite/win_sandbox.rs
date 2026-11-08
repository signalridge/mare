//! Windows sandbox, default tier (SPEC §2.2 / §5.9): a confined command can write inside the
//! workspace and its private temp directory but not elsewhere in the user's profile; PowerShell
//! pipelines work under the restricted token (default DACL); the report is honest (`partial`).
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
            return mare.proc.run({ cmd = "cmd.exe", args = args, cwd = CWD, sandbox = "workspace-write", timeout_ms = 60000 })
        end
        local inside = run({ "/c", "echo in> inside.txt" })
        local outside = run({ "/c", "echo out> " .. OUTSIDE })
        local temp = run({ "/c", "echo t> %TEMP%\\t.txt && type %TEMP%\\t.txt" })
        local ps = mare.proc.run({
            cmd = "powershell.exe",
            args = { "-NoProfile", "-NonInteractive", "-Command", "1..3 | ForEach-Object { $_ * 2 } | Out-String" },
            cwd = CWD, sandbox = "workspace-write", timeout_ms = 120000,
        })
        return inside.sandbox.mechanism, inside.sandbox.enforcement, inside.code, outside.code, temp.code,
            ps.stdout, inside.sandbox_failed or outside.sandbox_failed or ps.sandbox_failed
    "#,
    )
    .await;
    assert_eq!(failed, None, "the sandbox failed to start");
    assert_eq!(mech, "windows-acl");
    assert_eq!(enforcement, "partial", "reads and the network are not controlled by the default tier");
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
        local p = mare.pty.spawn({ cmd = "cmd.exe", cols = 100, rows = 30, sandbox = "workspace-write" })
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
