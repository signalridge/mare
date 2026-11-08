//! Windows sandbox, default tier (SPEC §2.2 / §5.9): a confined command can write inside the
//! workspace and its private temp directory but not elsewhere in the user's profile; PowerShell
//! pipelines work under the restricted token (default DACL); the report is honest (`partial`).
//!
//! Needs real Windows — Wine does not enforce restricted tokens or ACLs — so it runs on the
//! `windows-latest` CI job (or locally with MARE_WIN_SANDBOX_TEST=1 on Windows).
#![cfg(windows)]

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

async fn eval<T: mlua::FromLuaMulti>(h: &Host, code: &str) -> T {
    h.lua().load(code).set_name("=test").eval_async::<T>().await.unwrap()
}

#[tokio::test]
async fn win_sandbox_default_tier() {
    if std::env::var("CI").is_err() && std::env::var("MARE_WIN_SANDBOX_TEST").is_err() {
        eprintln!("skipped: set MARE_WIN_SANDBOX_TEST=1 to run on a local Windows machine");
        return;
    }
    tokio::task::LocalSet::new().run_until(inner()).await
}

async fn inner() {
    // the runner is the mare binary itself (`mare __sandbox-exec …`)
    unsafe { std::env::set_var("MARE_SANDBOX_HELPER", env!("CARGO_BIN_EXE_mare")) };
    let home = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("MARE_HOME", home.path()) };
    let work = tempfile::tempdir().unwrap();
    let cwd = dunce::canonicalize(work.path()).unwrap();
    // outside the workspace, normally writable by the user
    let outside = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap())
        .join(format!("mare-sbx-outside-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&outside);
    let h = Host::new(HostOptions {
        cwd: cwd.clone(),
        mode: Mode::Print,
        config: serde_json::json!({ "model": "faux/echo" }),
        load_init: false,
        project_trusted: false,
        args: serde_json::json!({}),
        no_user_plugins: true,
    })
    .await
    .unwrap();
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
    h.shutdown().await;
}
