//! Startup failures of plugins and config files (SPEC §3.3, §3.6 part five): which ones block
//! requests ([`ESSENTIAL_PLUGINS`], `required = true`, package plugins), the one short line each
//! is shown as, and what the frontends and Lua (`mare._plugin_failures()`) get of them.

use std::path::PathBuf;

use mlua::Value;

use mare_kernel::Kernel;

/// SPEC §3.3: the built-in plugins whose loss would silently drop safety or function — the
/// agent loop, model access, tool execution, the permission and sandbox policy, the session
/// store. A failure of one of them, or of any plugin providing one of their services (a
/// replacement), blocks every request; so does a failure of a plugin declaring `required = true`
/// or one belonging to an enabled package. Any other failure only warns, except that the llm
/// plugin refuses requests for the selected model while its provider plugin is failed.
pub const ESSENTIAL_PLUGINS: &[&str] = &["agent", "llm", "tools", "permissions", "session"];

/// What fixes a startup failure: the escape hatch (`nvim --clean`, `wezterm --skip-config`).
pub(crate) const STARTUP_FIX_HINT: &str = "fix it and /reload (or start clean: mare --clean)";

/// A plugin whose definition or start failed at startup, or a config file (init.lua) that
/// failed: each is isolated (lazy.nvim `Util.try`), shown once as one short line naming the
/// plugin, the phase and the place ([`Self::summary`]), and kept with its full error and
/// traceback (`/plugins`, `mare doctor`, the log) until a full /reload completes.
#[derive(Clone, Debug)]
pub(crate) struct PluginFailure {
    /// the plugin's name, or the config file's name (`init.lua`, `.mare/init.lua`)
    pub(crate) plugin: String,
    /// "definition", "setup", "start" (a dependency is missing) or "config" (a config file)
    pub(crate) phase: &'static str,
    /// the whole error, traceback included
    pub(crate) error: String,
    /// the plugin's source (file or directory) or the config file
    pub(crate) path: Option<PathBuf>,
    /// blocks every request (see [`ESSENTIAL_PLUGINS`]); otherwise a warning
    pub(crate) blocks: bool,
}

impl PluginFailure {
    pub(crate) fn plugin(
        plugin: &str,
        phase: &'static str,
        error: String,
        src: Option<&mare_kernel::PluginSource>,
        provide: &[String],
        required: bool,
    ) -> Self {
        let blocks = ESSENTIAL_PLUGINS.contains(&plugin)
            || provide.iter().any(|s| ESSENTIAL_PLUGINS.contains(&s.as_str()))
            || src.is_some_and(|s| s.origin == mare_kernel::Origin::Package)
            || required;
        let path = src.and_then(|s| s.path.clone());
        Self { plugin: plugin.to_string(), phase, error, path, blocks }
    }

    /// A config file that failed (WezTerm / Neovim): startup goes on with the built-in defaults
    /// plus what ran before the error; never blocks requests by itself.
    pub(crate) fn config_file(path: PathBuf, error: String) -> Self {
        let user = mare_config::user_init();
        let plugin = if path == user { "init.lua".to_string() } else { ".mare/init.lua".to_string() };
        Self { plugin, phase: "config", error, path: Some(path), blocks: false }
    }

    /// One line: what failed, in which phase and where, and the error without its traceback —
    /// "plugin `ap` setup failed (~/.config/mare/plugins/ap.lua:1): apply exploded".
    pub(crate) fn summary(&self) -> String {
        let (src, line, msg) = error_location(&self.error);
        // the place: the plugin's own file when the error is in it (Lua shortens chunk names
        // to "...tail"), else whatever source the error names
        let own = self
            .path
            .as_ref()
            .filter(|p| src.is_none_or(|s| p.to_string_lossy().ends_with(s.trim_start_matches("..."))));
        let place = match (own, src, line) {
            (Some(p), _, Some(l)) => Some(format!("{}:{l}", short_path(&file_of(p)))),
            (Some(p), _, None) => Some(short_path(&file_of(p))),
            (None, Some(s), Some(l)) => Some(format!("{s}:{l}")),
            _ => None,
        };
        let place = place.map(|p| format!(" ({p})")).unwrap_or_default();
        match self.phase {
            "config" => format!("{} failed{place}: {msg}", self.plugin),
            "start" => format!("plugin `{}` not started: {msg}", self.plugin),
            phase => format!("plugin `{}` {phase} failed{place}: {msg}", self.plugin),
        }
    }

    /// The notice shown once (TUI, plain mode, headless stderr): the summary, what it means for
    /// requests, and how to fix it.
    pub(crate) fn notice(&self) -> String {
        let consequence = if self.blocks {
            "requests are blocked"
        } else if self.phase == "config" {
            "started with the built-in defaults plus what ran before the error"
        } else {
            "requests continue without it"
        };
        format!("{} — {consequence}; {STARTUP_FIX_HINT}", self.summary())
    }
}

/// A plugin source's file (a directory plugin's `init.lua`).
fn file_of(p: &std::path::Path) -> PathBuf {
    if p.is_dir() { p.join("init.lua") } else { p.to_path_buf() }
}

/// A path for messages: under the home directory as `~/…`, else relative to the config
/// directory, else as it is.
fn short_path(p: &std::path::Path) -> String {
    let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_default();
    let shown = mare_shared::style::display_path(&p.to_string_lossy(), &home, 0);
    if shown.starts_with('~') {
        return shown;
    }
    let user = mare_config::user_init();
    match user.parent().and_then(|dir| p.strip_prefix(dir).ok()) {
        Some(rel) => rel.to_string_lossy().into_owned(),
        None => shown,
    }
}

/// The first line of an error, taken apart: the source and line it names (`…/ap.lua:1: …`, if
/// any) and the message without mlua's and the loader's prefixes.
fn error_location(error: &str) -> (Option<&str>, Option<u32>, &str) {
    let mut msg = error.lines().next().unwrap_or("").trim();
    // the loader's "loading plugin <name> (<file>): …"
    if let Some(rest) = msg.strip_prefix("loading plugin ")
        && let Some(at) = rest.find("): ")
    {
        msg = &rest[at + 3..];
    }
    loop {
        let before = msg;
        for prefix in ["failed: ", "runtime error: ", "syntax error: "] {
            msg = msg.strip_prefix(prefix).unwrap_or(msg);
        }
        if before == msg {
            break;
        }
    }
    // "<source>:<line>: <message>"
    let mut from = 0;
    while let Some(i) = msg[from..].find(':').map(|i| i + from) {
        let digits: String = msg[i + 1..].chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() && msg[i + 1 + digits.len()..].starts_with(": ") {
            let line = digits.parse().ok();
            return (Some(&msg[..i]), line, &msg[i + 1 + digits.len() + 2..]);
        }
        from = i + 1;
    }
    (None, None, msg)
}

/// The plugins that are defined but not active after `Kernel::start`, with the phase that failed
/// ("start": a missing dependency, "setup": `apply`) and their errors from the kernel's problems.
pub(crate) fn start_failures(kernel: &Kernel) -> Vec<PluginFailure> {
    let problems = kernel.problems();
    let mut out = vec![];
    for (name, _, _) in kernel.plugin_status().into_iter().filter(|(_, _, active)| !active) {
        let prefix = format!("plugin {name} ");
        let errors: Vec<&str> = problems.iter().filter_map(|p| p.strip_prefix(&prefix)).collect();
        let error = if errors.is_empty() { "failed: unknown error".to_string() } else { errors.join("; ") };
        // "plugin <name> not started: …" (a missing dependency) or "… failed: …" (`apply`)
        let (phase, error) = match error.strip_prefix("not started: ") {
            Some(rest) => ("start", rest.to_string()),
            None => ("setup", error),
        };
        out.push(match kernel.def(&name) {
            Some(d) => {
                let required = matches!(d.table.get::<Value>("required"), Ok(Value::Boolean(true)));
                PluginFailure::plugin(&name, phase, error, Some(&d.source), &d.provide, required)
            }
            None => PluginFailure::plugin(&name, phase, error, None, &[], false),
        });
    }
    out
}

/// What the frontend shows once at startup, each with its level: one short line per failure that
/// doesn't block, the reason requests are blocked (if they are), then the other problems.
/// Tracebacks stay in `/plugins`, `mare doctor` and the log.
pub(crate) fn startup_notices(
    failures: &[PluginFailure],
    blocked: Option<&str>,
    problems: Vec<String>,
) -> Vec<(String, &'static str)> {
    let mut out: Vec<(String, &'static str)> =
        failures.iter().filter(|f| !f.blocks).map(|f| (f.notice(), "warning")).collect();
    if let Some(b) = blocked {
        out.push((b.to_string(), "error"));
    }
    for p in problems {
        let covered = blocked.is_some_and(|b| b == p || b.contains(p.as_str()))
            || failures.iter().any(|f| p.starts_with(&format!("plugin {} ", f.plugin)) || p.ends_with(&f.error));
        if !covered {
            out.push((p, "warning"));
        }
    }
    out
}

/// `mare._plugin_failures()`: {{plugin, error, summary, phase, blocks, kind}}.
pub(crate) fn to_lua(lua: &mlua::Lua, failures: &[PluginFailure]) -> mlua::Result<mlua::Table> {
    let out = lua.create_table()?;
    for f in failures {
        let t = lua.create_table()?;
        t.set("plugin", f.plugin.as_str())?;
        t.set("error", f.error.as_str())?;
        t.set("summary", f.summary())?;
        t.set("phase", f.phase)?;
        t.set("blocks", f.blocks)?;
        t.set("kind", if f.phase == "config" { "config" } else { "plugin" })?;
        out.push(t)?;
    }
    Ok(out)
}
