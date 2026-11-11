//! `mare doctor`: config, auth, connectivity, plugin problems, runtime dir. Plugins add their
//! own checks by listening to the `doctor` event and appending to the passed table:
//!
//! ```lua
//! ctx:on("doctor", function(checks) table.insert(checks, { name = "mcp", ok = true, detail = "2 servers" }) end)
//! ```

use std::path::Path;

use anyhow::Result;
use mlua::{MultiValue, Table, Value};

use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

struct Report {
    failures: usize,
    /// ANSI colours: only on a terminal and without `NO_COLOR` (no-color.org; Codex doctor.rs)
    color: bool,
    /// `--json`: checks are collected and printed as one JSON document at the end
    json: Option<Vec<serde_json::Value>>,
}

impl Report {
    fn line(&mut self, ok: bool, name: &str, detail: &str) {
        self.check(ok, false, name, detail);
    }

    /// `warn`: shown with `!` (yellow) and never counted as a failure — something to know
    /// about that works (e.g. a credential overridden by another source, SPEC §3.3.2)
    fn check(&mut self, ok: bool, warn: bool, name: &str, detail: &str) {
        if !ok && !warn {
            self.failures += 1;
        }
        if let Some(j) = &mut self.json {
            let mut v = serde_json::json!({ "name": name.trim(), "ok": ok, "detail": detail });
            if warn {
                v["warn"] = serde_json::Value::Bool(true);
            }
            j.push(v);
            return;
        }
        let mark = if warn {
            "!"
        } else if ok {
            "✓"
        } else {
            "✗"
        };
        if self.color {
            let color = if warn {
                "33"
            } else if ok {
                "32"
            } else {
                "31"
            };
            println!("\x1b[{color}m{mark}\x1b[0m {name:<22} \x1b[2m{detail}\x1b[0m");
        } else {
            println!("{mark} {name:<22} {detail}");
        }
    }
}

/// Colour only when stdout is a terminal and `NO_COLOR` is unset or empty.
pub(crate) fn use_color() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

pub async fn run(cwd: &Path, trusted: bool, fix: bool, json: bool) -> Result<i32> {
    let mut r = Report { failures: 0, color: !json && use_color(), json: json.then(Vec::new) };
    if !json {
        println!("mare {} — doctor\n", env!("CARGO_PKG_VERSION"));
    }

    // directories and permissions: `--fix` only creates what's missing and tightens modes
    // (dirs 0700, credential / session files 0600) — nothing else is ever changed (SPEC §5.1)
    for (name, detail, ok) in fs_checks(fix) {
        r.line(ok, name, &detail);
    }

    // the terminal on every platform (SPEC §5.1 capability table; the startup probe refines it)
    {
        let var = |k: &str| std::env::var(k).ok();
        match mare_tui::termcaps::detect(&var) {
            Some(c) => {
                let yn = |b: bool| if b { "yes" } else { "no" };
                let mut d = format!(
                    "{}: truecolor {}, wide emoji {}, kitty keyboard {}, bracketed paste {}",
                    c.name,
                    yn(c.truecolor),
                    yn(c.emoji_wide),
                    yn(c.kitty_keyboard),
                    yn(c.bracketed_paste)
                );
                if let Some(q) = c.quirk {
                    d.push_str(" — ");
                    d.push_str(q);
                }
                r.line(c.quirk.is_none(), "terminal capabilities", &d);
            }
            None => r.line(
                true,
                "terminal capabilities",
                &format!(
                    "unknown terminal (TERM={}): capabilities come from the startup probe only",
                    var("TERM").unwrap_or_default()
                ),
            ),
        }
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

    // auth.json: a file that doesn't parse is reported, never treated as "no credentials" (the
    // per-provider sources come from the llm plugin's `credential sources` check below)
    let auth = mare_shared::paths::auth_file();
    if let Ok(text) = std::fs::read_to_string(&auth)
        && !text.trim().is_empty()
        && let Err(e) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&text)
    {
        r.line(
            false,
            "auth.json",
            &format!(
                "corrupt ({e}): saved credentials can't be read or changed until it's fixed — mare keeps a copy in auth.json.bak when it first notices; fix the file or delete it and log in again"
            ),
        );
    }
    #[cfg(unix)]
    if auth.exists() {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&auth).map(|m| m.permissions().mode() & 0o777).unwrap_or(0);
        r.line(mode & 0o077 == 0, "auth.json mode", &format!("{mode:o}"));
    }

    // connectivity: only the configured providers, by the llm plugin (`doctor` event below)

    // sandbox: the backend and the capability dimensions probed on this host (SPEC §5.9)
    let (ok, detail) = mare_binding::ossandbox::capability_summary();
    r.line(ok, "sandbox", &detail);
    // an approved escalation under restricted reads: kept sandboxed, or refused (SPEC §5.9) —
    // a warning only, it matters once a session restricts reads
    let b = mare_binding::ossandbox::backend();
    let (ok, detail) = mare_binding::deny_read::capability_line(b, &b.caps());
    r.check(ok, !ok, "sandbox deny-read", &detail);
    // Windows: Git Bash in the sandbox (SPEC §2.2) — the enhanced tier runs it with its directory
    // locked against the sandbox accounts; the default tier can't, so commands default to PowerShell
    if let Some((ok, warn, detail)) = mare_binding::ossandbox::msys_report() {
        r.check(ok, warn, "sandbox git bash", &detail);
    }
    // Windows: a workspace containing %TEMP% (home folder, `C:\`) shares its write access with
    // the private temp directory (SPEC §3.6) — allowed, reported
    let root = mare_binding::ossandbox::resolve(cwd);
    if let Some(note) = mare_binding::ossandbox::temp_isolation_note(std::slice::from_ref(&root)) {
        r.check(false, true, "sandbox temp", note);
    }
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
        let (mut checked, mut bad, mut torn) = (0usize, vec![], vec![]);
        for path in mare_store::index::session_files(&root) {
            match mare_store::check_file(&path) {
                Ok(n) => {
                    checked += 1;
                    // a half-written last entry (crash mid-write): normal, cut before the next
                    // append — listed so a crash leaves a trace (SPEC §3.6 part four)
                    if n > 0 {
                        torn.push(format!("{} ({n} bytes)", path.display()));
                    }
                }
                Err(e) => bad.push(format!("{}: {e}", path.display())),
            }
        }
        if bad.is_empty() {
            r.line(true, "session files", &format!("{checked} parsed"));
        } else {
            r.line(false, "session files", &format!("damaged (view read-only or fork): {}", bad.join("; ")));
        }
        if !torn.is_empty() {
            r.check(
                false,
                true,
                "session torn writes",
                &format!("half-written last entry, ignored and cut at the next resume: {}", torn.join("; ")),
            );
        }
        session_index(&mut r, &root);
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
            // `override = true` replaced a same-name definition (SPEC §3.5.1)
            for (name, was) in host.kernel.plugin_overrides() {
                let what = if was == mare_kernel::Origin::Builtin {
                    "built-in".to_string()
                } else {
                    format!("{} plugin", was.as_str())
                };
                r.line(true, "  override", &format!("{name} overrides {what} {name}"));
            }
            // configured writable directories that don't exist: the permissions plugin skips them
            // (sandbox roots must be existing directories) — say so instead of silently
            let missing = missing_writable_dirs(&host.kernel.config(), cwd);
            if !missing.is_empty() {
                r.check(
                    false,
                    true,
                    "sandbox writable",
                    &format!(
                        "configured writable directories don't exist and are skipped (not writable in the sandbox): {}",
                        missing.join(", ")
                    ),
                );
            }
            let lua = host.lua();
            let policy = mare_binding::ossandbox::current(lua);
            let sandbox = policy.as_ref().map_or("none", |p| p.level.as_str());
            if host.service_table("permissions").is_some() {
                let provider = host
                    .kernel
                    .service_provider("permissions")
                    .map(|(name, origin)| format!("{name} ({})", origin.as_str()))
                    .unwrap_or_else(|| "unknown provider".into());
                let detail = format!(
                    "permissions service: {provider}; session sandbox: {sandbox}; provider behavior is not verified; policy hooks may add restrictions"
                );
                r.check(policy.is_some(), policy.is_none(), "permission policy", &detail);
            } else {
                r.check(
                    false,
                    true,
                    "permission policy",
                    &format!("no permissions service; session sandbox: {sandbox}; built-in approvals unavailable; other policy hooks may apply"),
                );
            }
            let checks: Table = lua.create_table()?;
            // key bindings a terminal / multiplexer is known to take first (SPEC §5.1)
            {
                let binds: Vec<(String, String)> = host
                    .ui
                    .keymap
                    .read()
                    .map(|m| mare_shared::bindings::Layer::ALL.iter().flat_map(|&l| m.bindings(l)).collect())
                    .unwrap_or_default();
                let mut table = mare_tui::keyconflict::builtin();
                if let Some(list) = host.kernel.config().get("key_conflicts").and_then(|v| v.as_array().cloned()) {
                    for e in list {
                        let s = |k: &str| e.get(k).and_then(|v| v.as_str()).map(str::to_string);
                        if let Some(key) = s("key") {
                            table.push(mare_tui::keyconflict::Entry {
                                key,
                                terminal: s("terminal").unwrap_or_else(|| "any".into()),
                                by: s("by").unwrap_or_else(|| "the terminal or OS".into()),
                                fix: s("fix").unwrap_or_else(|| "rebind it in mare".into()),
                            });
                        }
                    }
                }
                let terms = mare_tui::keyconflict::terminal_id(&|k| std::env::var(k).ok());
                let found = mare_tui::keyconflict::find(&binds, &table, &terms);
                let detail = if found.is_empty() {
                    "none for this terminal".to_string()
                } else {
                    found
                        .iter()
                        .map(|c| format!("{} ({}) — {}; {}", c.key, c.action, c.by, c.fix))
                        .collect::<Vec<_>>()
                        .join("; ")
                };
                r.line(found.is_empty(), "key conflicts", &detail);
            }
            host.kernel.emit("doctor", MultiValue::from_vec(vec![Value::Table(checks.clone())])).await;
            for c in checks.sequence_values::<Table>().flatten() {
                let name: String =
                    c.get::<Option<String>>("name").ok().flatten().unwrap_or_else(|| "plugin check".into());
                let ok = c.get::<Option<bool>>("ok").ok().flatten().unwrap_or(false);
                let warn = c.get::<Option<bool>>("warn").ok().flatten().unwrap_or(false);
                let detail = c.get::<Option<String>>("detail").ok().flatten().unwrap_or_default();
                r.check(ok, warn, &name, &detail);
            }
            host.shutdown().await;
        }
        Err(e) => r.line(false, "plugins", &format!("{e:#}")),
    }

    if let Some(checks) = r.json.take() {
        let doc = serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "ok": r.failures == 0,
            "failures": r.failures,
            "checks": checks,
        });
        println!("{}", serde_json::to_string_pretty(&doc)?);
        return Ok(if r.failures == 0 { 0 } else { 1 });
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

/// The `permissions` plugin's configured writable directories (`writable`, and each extra preset's
/// `writable`) that aren't existing directories, resolved like `mare.fs.resolve` (`~` expanded,
/// relative to `cwd`). The plugin drops these from the sandbox roots without a word.
/// The session index (`<sessions>/index.sqlite`, SPEC §6.7): ok / created / rebuilt (an
/// unusable file set aside) / degraded (can't be opened: listings scan the session files), and
/// its rows against the session files after a reconcile.
fn session_index(r: &mut Report, root: &Path) {
    let files = mare_store::index::session_files(root).len();
    let s = match mare_store::index::ready(root, &mare_shared::paths::legacy_session_indexes()) {
        Ok(s) => s,
        Err(e) => {
            r.line(false, "session index", &format!("degraded, /resume scans the session files: {e:#}"));
            return;
        }
    };
    let rec = mare_store::index::reconcile(&s);
    let ix = s.lock().unwrap_or_else(|e| e.into_inner());
    let rows = ix.count().unwrap_or(-1);
    let (state, warn) = match ix.status() {
        mare_store::index::Status::Ok => ("ok".to_string(), false),
        mare_store::index::Status::Created => ("created".to_string(), false),
        mare_store::index::Status::Rebuilt(why) => (format!("rebuilt ({why})"), true),
    };
    let note = match rec {
        Ok(rec) if rec.failed > 0 => format!("; {} files without a session header aren't indexed", rec.failed),
        Ok(_) => String::new(),
        Err(e) => format!("; reconcile failed: {e:#}"),
    };
    let ok = !warn && note.is_empty() && rows == files as i64;
    let detail = format!("{state}: {rows} rows, {files} session files ({} journal){note}", ix.journal_mode());
    r.check(ok, true, "session index", &detail);
}

fn missing_writable_dirs(config: &serde_json::Value, cwd: &Path) -> Vec<String> {
    let Some(perm) = config.get("plugins").and_then(|p| p.get("permissions")) else { return vec![] };
    let mut lists = vec![perm.get("writable")];
    if let Some(presets) = perm.get("presets").and_then(|p| p.as_object()) {
        lists.extend(presets.values().map(|p| p.get("writable")));
    }
    let mut out: Vec<String> = vec![];
    for raw in lists.into_iter().flatten().filter_map(|l| l.as_array()).flatten().filter_map(|v| v.as_str()) {
        let p = mare_binding::ossandbox::expand(raw, cwd);
        let shown = p.display().to_string();
        if !p.is_dir() && !out.contains(&shown) {
            out.push(shown);
        }
    }
    out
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
