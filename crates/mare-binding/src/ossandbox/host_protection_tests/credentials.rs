//! Default credential stores and mare's own credential files (`auth.json`, `auth.json.bak`,
//! MCP OAuth tokens) are hidden from confined commands (#1158).
//!
//! Cases ported from dim `crates/dim-agent-capabilities/tests/host_platform_flow.rs:5210`
//! (`model_a_sandbox_blocks_sensitive_reads_allows_grants_and_worktrees_inside_product_home`):
//! a fake home with SSH/AWS/netrc secrets, a readable control file outside them, and a store the
//! user re-allows. The stores follow dim `docs/decisions/permission-sandbox-and-access.md:36`.

use super::*;

const CHILD: &str = "MARE_TEST_CREDENTIAL_STORES";

// ssh_key, aws and control are read only by the bwrap (Linux) test
#[cfg_attr(not(target_os = "linux"), expect(dead_code))]
struct Home {
    home: PathBuf,
    ws: PathBuf,
    ssh_key: PathBuf,
    aws: PathBuf,
    netrc: PathBuf,
    cargo: PathBuf,
    browser: Option<PathBuf>,
    auth: PathBuf,
    auth_bak: PathBuf,
    mcp_oauth: PathBuf,
    control: PathBuf,
}

/// Fixture in the child's fake `HOME` / `MARE_HOME`.
fn fixture() -> Home {
    let home = dunce::canonicalize(std::env::var("HOME").unwrap()).unwrap();
    let ws = home.join("proj");
    let ssh_key = home.join(".ssh/id_test");
    let aws = home.join(".aws/credentials");
    let netrc = home.join(".netrc");
    let cargo = home.join(".cargo/credentials.toml");
    let browser = browser_profile(&home);
    let auth = mare_shared::paths::auth_file();
    let auth_bak = auth.with_file_name("auth.json.bak");
    let mcp_oauth = mare_shared::paths::state_dir().join("mcp-oauth/srv-0123456789abcdef.json");
    let control = home.join("notes.txt");
    for (file, body) in [
        (&ssh_key, "ssh-secret-sentinel"),
        (&aws, "aws-secret-sentinel"),
        (&netrc, "netrc-secret-sentinel"),
        (&cargo, "cargo-secret-sentinel"),
        (&auth, "auth-secret-sentinel"),
        (&auth_bak, "auth-bak-secret-sentinel"),
        (&mcp_oauth, "mcp-oauth-secret-sentinel"),
        (&control, "control-visible"),
    ] {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    }
    if let Some(file) = &browser {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "cookie-secret-sentinel").unwrap();
    }
    std::fs::create_dir_all(&ws).unwrap();
    Home { home, ws, ssh_key, aws, netrc, cargo, browser, auth, auth_bak, mcp_oauth, control }
}

/// A Firefox cookie store in this OS's profile directory.
fn browser_profile(home: &Path) -> Option<PathBuf> {
    let profiles = if cfg!(target_os = "linux") {
        ".mozilla/firefox"
    } else if cfg!(target_os = "macos") {
        "Library/Application Support/Firefox"
    } else {
        return None;
    };
    Some(home.join(profiles).join("p/cookies.sqlite"))
}

fn policy(lua: &Lua, ws: &Path, readable: &[&Path]) -> Policy {
    let t = lua.create_table().unwrap();
    t.set("level", "workspace-write").unwrap();
    t.set("network", true).unwrap();
    t.set("readable", readable.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>()).unwrap();
    Policy::from_lua(lua, &Value::Table(t), ws).unwrap().unwrap()
}

fn run_child(test: &str, marker: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("ossandbox::host_protection_tests::credentials::{test}"), "--nocapture"])
        .env(CHILD, "1")
        .env("HOME", &home)
        .env("MARE_HOME", tmp.path().join("mare-home"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{test} child failed:\nstdout:\n{stdout}\nstderr:\n{stderr}");
    for line in stderr.lines().filter(|l| l.contains("SKIPPED")) {
        eprintln!("{line}");
    }
    assert!(stdout.contains(marker), "{test} child did not finish:\nstdout:\n{stdout}\nstderr:\n{stderr}");
}

/// The Seatbelt profile denies every existing default store and `auth.json`; naming a store in
/// `readable` leaves it open while the others stay denied.
#[test]
fn seatbelt_denies_default_credential_stores_unless_readable() {
    if std::env::var(CHILD).is_err() {
        return run_child("seatbelt_denies_default_credential_stores_unless_readable", "SEATBELT_CREDENTIALS_OK");
    }
    let h = fixture();
    let lua = Lua::new();
    let deny = |p: &Path| format!("  (subpath \"{}\")", p.display());
    let profile = policy(&lua, &h.ws, &[]).seatbelt(None);
    let mcp_oauth_dir = h.mcp_oauth.parent().unwrap().to_path_buf();
    let browser_dir = h.browser.as_ref().map(|f| f.parent().unwrap().parent().unwrap().to_path_buf());
    for store in [
        h.home.join(".ssh"),
        h.home.join(".aws"),
        h.netrc.clone(),
        h.cargo.clone(),
        h.auth.clone(),
        h.auth_bak.clone(),
        mcp_oauth_dir,
    ]
    .into_iter()
    .chain(browser_dir)
    {
        assert!(profile.contains(&deny(&store)), "{} must be denied:\n{profile}", store.display());
    }
    assert!(!profile.contains(&deny(&h.home.join(".kube"))), "a missing store adds no rule:\n{profile}");

    let reopened = policy(&lua, &h.ws, &[&h.home.join(".ssh")]).seatbelt(None);
    assert!(!reopened.contains(&deny(&h.home.join(".ssh"))), "a readable store stays open:\n{reopened}");
    assert!(reopened.contains(&deny(&h.home.join(".aws"))), "other stores stay denied:\n{reopened}");
    println!("SEATBELT_CREDENTIALS_OK");
}

/// bubblewrap hides the default stores and `auth.json` from a real confined `cat`, keeps other
/// home files readable, and re-opens a store named in `readable`.
#[cfg(target_os = "linux")]
#[test]
fn bwrap_hides_default_credential_stores_unless_readable() {
    if std::env::var(CHILD).is_err() {
        if !require_bwrap_or_skip("bwrap_hides_default_credential_stores_unless_readable") {
            return;
        }
        return run_child("bwrap_hides_default_credential_stores_unless_readable", "BWRAP_CREDENTIALS_OK");
    }
    let h = fixture();
    let lua = Lua::new();
    let cat = |p: &Policy, file: &Path| {
        let mut args = p.bwrap_args(&h.ws);
        args.extend(["--".into(), "/bin/cat".into(), file.to_string_lossy().into_owned()]);
        let out = std::process::Command::new(super::super::bwrap::bwrap_exec()).args(&args).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let p = policy(&lua, &h.ws, &[]);
    assert_eq!(cat(&p, &h.control), "control-visible", "an ordinary home file stays readable");
    for file in
        [&h.ssh_key, &h.aws, &h.netrc, &h.cargo, &h.auth, &h.auth_bak, &h.mcp_oauth].into_iter().chain(&h.browser)
    {
        assert!(!cat(&p, file).contains("sentinel"), "{} must be hidden", file.display());
    }
    let reopened = policy(&lua, &h.ws, &[&h.home.join(".ssh")]);
    assert_eq!(cat(&reopened, &h.ssh_key), "ssh-secret-sentinel", "a readable store is visible");
    assert!(!cat(&reopened, &h.aws).contains("sentinel"), "other stores stay hidden");
    let cargo = policy(&lua, &h.ws, &[&h.cargo]);
    assert_eq!(cat(&cargo, &h.cargo), "cargo-secret-sentinel", "a readable credential file is visible");
    println!("BWRAP_CREDENTIALS_OK");
}
