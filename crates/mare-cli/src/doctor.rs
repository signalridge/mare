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

pub async fn run(cwd: &Path, trusted: bool) -> Result<i32> {
    let mut r = Report { failures: 0 };
    println!("mare {} — doctor\n", env!("CARGO_PKG_VERSION"));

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

    // session integrity checkpoints (SPEC §3.6 part four): resuming compares only the anchor,
    // so the prefix SHA-256 is recomputed here — the one place that reads whole histories
    {
        let index = mare_shared::paths::session_index_file();
        let (mut checked, mut bad) = (0usize, vec![]);
        for (path, c) in mare_store::index::all_checkpoints(&index) {
            match mare_store::verify_checkpoint(&path, &c) {
                Ok(Some(true)) => checked += 1,
                Ok(Some(false)) => bad.push(path.display().to_string()),
                Ok(None) => {}
                Err(e) => bad.push(format!("{}: {e}", path.display())),
            }
        }
        if bad.is_empty() {
            r.line(true, "session checkpoints", &format!("{checked} verified"));
        } else {
            r.line(false, "session checkpoints", &format!("changed since recorded: {}", bad.join(", ")));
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
