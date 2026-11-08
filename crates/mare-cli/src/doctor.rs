//! `mare doctor`: config, auth, connectivity, plugin problems, runtime dir. Plugins add their
//! own checks by listening to the `doctor` event and appending to the passed table:
//!
//! ```lua
//! ctx:on("doctor", function(checks) table.insert(checks, { name = "mcp", ok = true, detail = "2 servers" }) end)
//! ```

use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use mlua::{MultiValue, Table, Value};

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

struct Report {
    failures: usize,
}

impl Report {
    fn line(&mut self, ok: bool, name: &str, detail: &str) {
        if !ok {
            self.failures += 1;
        }
        let (mark, color) = if ok { ("✓", "32") } else { ("✗", "31") };
        println!("\x1b[{color}m{mark}\x1b[0m {name:<22} \x1b[2m{detail}\x1b[0m");
    }
}

async fn reachable(url: &str) -> Result<u16, String> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build().map_err(|e| e.to_string())?;
    client.get(url).send().await.map(|r| r.status().as_u16()).map_err(|e| e.to_string())
}

pub async fn run(cwd: &Path, trusted: bool, fix: bool) -> Result<i32> {
    let mut r = Report { failures: 0 };
    println!("mare {} — doctor\n", env!("CARGO_PKG_VERSION"));

    // directories and permissions: `--fix` only creates what's missing and tightens modes
    // (dirs 0700, credential / session files 0600) — nothing else is ever changed (SPEC §5.1)
    for (name, detail, ok) in fs_checks(fix) {
        r.line(ok, name, &detail);
    }

    // Windows: legacy conhost and Windows Terminal key forwarding (SPEC §2.2)
    if cfg!(windows) {
        let var = |k: &str| std::env::var(k).ok();
        for (ok, name, detail) in crate::terminal::check(&var) {
            r.line(ok, name, &detail);
        }
    }

    // config
    let init = mare_config::user_init();
    match mare_plugin::config_load::load(cwd, trusted).await {
        Ok(cfg) => {
            let detail =
                if init.exists() { init.display().to_string() } else { "no init.lua (mare init creates one)".into() };
            r.line(true, "config", &detail);
            let model = cfg.get_str("model").unwrap_or("(default)").to_string();
            r.line(true, "model", &model);
            // typos / type errors in mare.setup, mare.o and mare.plugin (did-you-mean warnings)
            r.line(
                cfg.warnings.is_empty(),
                "config options",
                &if cfg.warnings.is_empty() {
                    "no unknown names or type errors".into()
                } else {
                    cfg.warnings.join("; ")
                },
            );
        }
        Err(e) => r.line(false, "config", &format!("{e:#}")),
    }

    // auth
    let auth = mare_shared::paths::auth_file();
    let stored: Vec<String> = std::fs::read_to_string(&auth)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.as_object().map(|o| o.keys().cloned().collect()))
        .unwrap_or_default();
    let env_keys: Vec<&str> = [
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "DEEPSEEK_API_KEY",
        "MOONSHOT_API_KEY",
        "OPENROUTER_API_KEY",
    ]
    .into_iter()
    .filter(|k| std::env::var(k).is_ok_and(|v| !v.is_empty()))
    .collect();
    let any = !stored.is_empty() || !env_keys.is_empty();
    let mut detail = vec![];
    if !stored.is_empty() {
        detail.push(format!("auth.json: {}", stored.join(", ")));
    }
    if !env_keys.is_empty() {
        detail.push(format!("env: {}", env_keys.join(", ")));
    }
    if !any {
        detail.push("no credentials — run /login".into());
    }
    r.line(any, "credentials", &detail.join("; "));
    #[cfg(unix)]
    if auth.exists() {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&auth).map(|m| m.permissions().mode() & 0o777).unwrap_or(0);
        r.line(mode & 0o077 == 0, "auth.json mode", &format!("{mode:o}"));
    }

    // connectivity (best effort, short timeouts)
    for (name, url) in [
        ("chatgpt.com", "https://chatgpt.com/"),
        ("api.openai.com", "https://api.openai.com/v1/models"),
        ("api.anthropic.com", "https://api.anthropic.com/v1/models"),
    ] {
        match reachable(url).await {
            Ok(code) => r.line(true, name, &format!("reachable (HTTP {code})")),
            Err(e) => r.line(false, name, &e),
        }
    }

    // sandbox: the backend and the capability dimensions probed on this host (SPEC §5.9)
    let (ok, detail) = mare_binding::ossandbox::capability_summary();
    r.line(ok, "sandbox", &detail);
    r.line(true, "network rules", mare_binding::netauth::GUARANTEE);
    // OSC 52 copy inside tmux needs `set-clipboard on` (SPEC §8.1, Codex clipboard_copy.rs)
    if std::env::var_os("TMUX").is_some() {
        let v = std::process::Command::new("tmux")
            .args(["show", "-gv", "set-clipboard"])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        match v.as_deref() {
            Some("on") | Some("external") => r.line(true, "tmux clipboard", "set-clipboard is on (OSC 52 copy works)"),
            Some(other) => r.line(
                false,
                "tmux clipboard",
                &format!("set-clipboard is {other:?}: copying from the live area won't reach the system clipboard — add `set -g set-clipboard on` to tmux.conf"),
            ),
            None => r.line(false, "tmux clipboard", "couldn't run `tmux show -gv set-clipboard`"),
        }
        // Shift+Enter inside tmux arrives as plain Enter unless tmux forwards extended keys
        // (SPEC §8.1 part two; mare's own modifyOtherKeys parsing comes later)
        let ek = std::process::Command::new("tmux")
            .args(["show", "-gv", "extended-keys"])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        match ek.as_deref() {
            Some("on") | Some("always") => r.line(true, "tmux keys", "extended-keys is on"),
            _ => r.line(
                false,
                "tmux keys",
                "extended-keys is off: Shift+Enter arrives as Enter — use `\\` + Enter or Alt+Enter for a newline, or add `set -g extended-keys on` to tmux.conf",
            ),
        }
    }
    // stdout/stderr capture (SPEC §6.4.1 外部输出): what mare can intercept is shown above the
    // live area; a program that opens the terminal device itself is outside that guarantee
    r.line(
        true,
        "external output",
        "output written to mare's stdout/stderr (plugins, libraries, child processes) is captured above the input box; programs that write to the terminal device directly can still disturb the screen",
    );

    // session files (SPEC §3.6 part four): resuming trusts the checkpoint (length + mtime) and
    // parses only what follows it, so a damaged older prefix shows up here — the one place that
    // strictly parses every session in full
    {
        let root = mare_shared::paths::sessions_dir();
        let (mut checked, mut bad) = (0usize, vec![]);
        for path in mare_store::index::session_files(&root) {
            match mare_store::read_entries(&path) {
                Ok(_) => checked += 1,
                Err(e) => bad.push(format!("{}: {e}", path.display())),
            }
        }
        if bad.is_empty() {
            r.line(true, "session files", &format!("{checked} parsed"));
        } else {
            r.line(false, "session files", &format!("damaged (view read-only or fork): {}", bad.join("; ")));
        }
    }

    // runtime dir
    match mare_plugin::runtime::ensure() {
        Ok(d) => r.line(true, "runtime", &d.display().to_string()),
        Err(e) => r.line(false, "runtime", &e.to_string()),
    }

    // plugins (+ checks contributed by plugins via the `doctor` event)
    let opts = HostOptions {
        cwd: cwd.to_path_buf(),
        mode: Mode::Print,
        config: serde_json::json!({}),
        load_init: true,
        project_trusted: trusted,
        args: serde_json::json!({ "no_session": true }),
        no_user_plugins: false,
    };
    match Host::new(opts).await {
        Ok(host) => {
            let problems = host.kernel.problems();
            let names = host.kernel.plugin_status();
            let active = names.iter().filter(|p| p.2).count();
            r.line(problems.is_empty(), "plugins", &format!("{active}/{} active", names.len()));
            for p in &problems {
                r.line(false, "  plugin", p);
            }
            let lua = host.lua();
            let checks: Table = lua.create_table()?;
            host.kernel.emit("doctor", MultiValue::from_vec(vec![Value::Table(checks.clone())])).await;
            for c in checks.sequence_values::<Table>().flatten() {
                let name: String =
                    c.get::<Option<String>>("name").ok().flatten().unwrap_or_else(|| "plugin check".into());
                let ok = c.get::<Option<bool>>("ok").ok().flatten().unwrap_or(false);
                let detail = c.get::<Option<String>>("detail").ok().flatten().unwrap_or_default();
                r.line(ok, &name, &detail);
            }
            host.shutdown().await;
        }
        Err(e) => r.line(false, "plugins", &format!("{e:#}")),
    }

    println!();
    if r.failures == 0 {
        println!("all checks passed");
        Ok(0)
    } else {
        println!("{} check(s) failed", r.failures);
        Ok(1)
    }
}

/// Directory and permission checks; with `fix`, create missing directories and set 0700 / 0600.
fn fs_checks(fix: bool) -> Vec<(&'static str, String, bool)> {
    use mare_shared::paths;
    let mut out = vec![];
    let mut missing = vec![];
    for d in [paths::config_dir(), paths::state_dir(), paths::data_dir(), paths::sessions_dir(), paths::log_dir()] {
        if !d.exists() {
            if fix && std::fs::create_dir_all(&d).is_ok() {
                set_mode(&d, 0o700);
            } else {
                missing.push(d.display().to_string());
            }
        }
    }
    out.push((
        "directories",
        if missing.is_empty() {
            "present".into()
        } else {
            format!("missing: {} (mare doctor --fix creates them)", missing.join(", "))
        },
        missing.is_empty(),
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut loose = vec![];
        let mut check = |p: std::path::PathBuf, want: u32| {
            let Ok(m) = std::fs::metadata(&p) else { return };
            if m.permissions().mode() & 0o077 != 0 {
                if fix {
                    set_mode(&p, want);
                } else {
                    loose.push(p.display().to_string());
                }
            }
        };
        check(paths::auth_file(), 0o600);
        check(paths::sessions_dir(), 0o700);
        check(paths::state_dir(), 0o700);
        if let Ok(rd) = std::fs::read_dir(paths::sessions_dir()) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "jsonl") {
                    check(p, 0o600);
                }
            }
        }
        out.push((
            "permissions",
            if loose.is_empty() {
                "credentials and sessions are private".into()
            } else {
                format!("readable by group/others: {} (mare doctor --fix sets 0700 / 0600)", loose.join(", "))
            },
            loose.is_empty(),
        ));
    }
    out
}

fn set_mode(p: &std::path::Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    {
        let _ = (p, mode);
    }
}
