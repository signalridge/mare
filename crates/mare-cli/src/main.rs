// Host setup installs process-wide network approval and environment state.
#[cfg(test)]
pub(crate) static HOST_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

use std::io::IsTerminal;
use std::path::Path;

use anyhow::Result;

mod acp;
#[cfg(not(feature = "bench-system-allocator"))]
mod alloc;
mod app;
/// In-process TUI driver for the e2e tests (not a public API).
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use app::testkit;
#[cfg(unix)]
mod askpass;
mod cli;
mod commands;
mod diagnostics;
mod doctor;
mod editor_cmd;
mod hardening;
mod headless;
mod headless_output;
mod login_cmd;
mod not_sent;
mod peer;
mod plain;
mod plugins_cmd;
#[doc(hidden)]
pub mod rpc;
mod sandbox_cmd;
mod session_addr;
mod session_cmd;
mod signals;
mod startup_error;
mod terminal;
mod test_cmd;
mod update_cmd;
mod web;

use mare_config::Config;
use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

use cli::{Cli, Cmd, parse_cli_with_discovery};
use diagnostics::{CrashGuard, init_logging, install_crash_hook};
pub(crate) use diagnostics::{TUI_ACTIVE, write_crash_report};

static PROTOCOL_STDOUT: std::sync::OnceLock<std::fs::File> = std::sync::OnceLock::new();

/// Redirect OS fd 1 onto stderr for protocol-framed stdout modes (`--json`, `--rpc`, `acp`)
/// while retaining a cloned handle to the real protocol stdout for the dedicated writer.
pub(crate) fn detach_protocol_stdout() {
    let _ = PROTOCOL_STDOUT.get_or_init(|| {
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
            let saved = std::io::stdout().as_fd().try_clone_to_owned().expect("clone stdout fd");
            // SAFETY: STDERR_FILENO (2) and STDOUT_FILENO (1) are valid standard descriptors.
            unsafe {
                libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO);
            }
            std::fs::File::from(saved)
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsHandle;
            let saved = std::io::stdout().as_handle().try_clone_to_owned().expect("clone stdout handle");
            std::fs::File::from(saved)
        }
    });
}

/// Clone the dedicated protocol stdout handle (or process stdout if not detached).
pub(crate) fn clone_protocol_stdout() -> std::io::Result<std::fs::File> {
    if let Some(file) = PROTOCOL_STDOUT.get() {
        return file.try_clone();
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        Ok(std::fs::File::from(std::io::stdout().as_fd().try_clone_to_owned()?))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        Ok(std::fs::File::from(std::io::stdout().as_handle().try_clone_to_owned()?))
    }
}

/// Raw fd of the real protocol stdout (falls back to `STDOUT_FILENO` when not detached).
#[cfg(unix)]
pub(crate) fn protocol_stdout_raw_fd() -> libc::c_int {
    use std::os::fd::AsRawFd;
    PROTOCOL_STDOUT.get().map_or(libc::STDOUT_FILENO, AsRawFd::as_raw_fd)
}

/// Write one newline-delimited protocol record to the dedicated protocol stdout.
pub(crate) fn write_protocol_stdout_line(line: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(file) = PROTOCOL_STDOUT.get() {
        let mut cloned = file.try_clone()?;
        writeln!(cloned, "{line}")?;
        return cloned.flush();
    }
    let mut out = std::io::stdout().lock();
    writeln!(out, "{line}")?;
    out.flush()
}

fn quote_at_mention_path(path: &str) -> String {
    let escaped = path.replace('\\', "\\\\");
    if !path.contains('"') {
        format!("@\"{escaped}\"")
    } else if !path.contains('\'') {
        format!("@'{escaped}'")
    } else {
        let escaped = escaped.replace('"', "\\\"");
        format!("@\"{escaped}\"")
    }
}

fn join_prompt_args(args: &[String], cwd: &std::path::Path) -> String {
    args.iter()
        .map(|a| {
            if let Some(p) = a.strip_prefix('@')
                && (p.chars().any(char::is_whitespace) || p.contains('"'))
                && !p.starts_with('"')
                && !p.starts_with('\'')
                && std::fs::symlink_metadata(cwd.join(p)).is_ok()
            {
                quote_at_mention_path(p)
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `mare` binary's entry point (`src/bin/mare.rs` calls this).
pub fn main() -> Result<()> {
    let first_arg = std::env::args_os().nth(1);
    let first_arg = first_arg.as_deref();
    if first_arg == Some(std::ffi::OsStr::new(mare_binding::sandbox::WORKER_ARG)) {
        hardening::apply();
        return mare_binding::sandbox::worker_main();
    }
    // `mare __sandbox-exec …`: the Windows sandbox runner (spawned in place of a confined
    // command, like sandbox-exec / bwrap) — no runtime, no config, just start and mirror the child
    if first_arg == Some(std::ffi::OsStr::new(mare_binding::winsandbox::RUNNER_ARG)) {
        let args: Vec<String> = std::env::args_os().skip(2).map(|a| a.to_string_lossy().into_owned()).collect();
        mare_binding::platform::exit(mare_binding::winsandbox::runner_main(&args));
    }
    // `mare __netns-proxy …`: inside bubblewrap's network namespace, the loopback bridge to the
    // sandbox proxy, then the confined command (Linux `net_proxy`)
    #[cfg(target_os = "linux")]
    if first_arg == Some(std::ffi::OsStr::new(mare_binding::ossandbox::NETNS_ARG)) {
        let args: Vec<String> = std::env::args_os().skip(2).map(|a| a.to_string_lossy().into_owned()).collect();
        mare_binding::platform::exit(mare_binding::ossandbox::netns_main(&args));
    }
    // `mare __sandbox-selftest …`: the enhanced tier's self-test, run inside the sandbox
    if first_arg == Some(std::ffi::OsStr::new(mare_binding::winsandbox_user::SELFTEST_ARG)) {
        let args: Vec<String> = std::env::args_os().skip(2).map(|a| a.to_string_lossy().into_owned()).collect();
        mare_binding::platform::exit(mare_binding::winsandbox_user::selftest_main(&args));
    }
    // before any thread exists: no core dumps / debugger attach / LD_* or DYLD_* injection
    hardening::apply();
    if !matches!(first_arg, Some(a) if a == "askpass") {
        maybe_relaunch_with_staged_update();
    }
    mare_shared::ui::install_hooks(mare_tui::hooks());
    mare_shared::profile::start();
    let parsed = parse_cli_with_discovery(|pre_cwd, no_plugins, cli_trust| {
        let Ok(disc_rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            return Vec::new();
        };
        let disc_local = tokio::task::LocalSet::new();
        disc_local.block_on(&disc_rt, mare_host::discover_cli_flags(pre_cwd, no_plugins, cli_trust))
    });
    mare_shared::profile::mark("cli parsed");
    if parsed.cli.startuptime.is_some() || parsed.cli.profile_startup {
        mare_shared::profile::enable_startup_profile();
        let every = std::env::var("MARE_PROFILE_LUA_EVERY")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(1_000_000);
        mare_shared::profile::enable_lua_sampling(every);
    }
    init_logging();
    mare_shared::profile::mark("logging");
    install_crash_hook();
    let _crash = CrashGuard;
    // Actor model: the main Lua VM / HostManager / WebRegistry stay thread-affine on `local`.
    // Managed Web/RPC server mode (`Mode::Rpc`) uses a small multi-threaded Tokio worker pool
    // so Send transport tasks stay responsive while Lua is busy; single-session/interactive modes
    // keep `current_thread`.
    let rt = if use_multi_thread_runtime(&parsed.cli) {
        tokio::runtime::Builder::new_multi_thread().worker_threads(managed_worker_threads()).enable_all().build()?
    } else {
        tokio::runtime::Builder::new_current_thread().enable_all().build()?
    };
    let local = tokio::task::LocalSet::new();
    let code = match local.block_on(&rt, run(parsed.cli, parsed.flags)) {
        Ok(code) => code,
        Err(e) if signals::is_broken_pipe_err(&e) => signals::STDOUT_CLOSED_CODE,
        Err(e) => return Err(e),
    };
    rt.shutdown_timeout(std::time::Duration::from_millis(200));
    signals::finish_process(code);
}

async fn run(cli: Cli, cli_flags: serde_json::Map<String, serde_json::Value>) -> Result<i32> {
    signals::install_forceable_shutdown()?;
    let pre_json = cli.command.is_none() && (cli.json || cli.mode.as_deref() == Some("json"));
    let cwd = match &cli.cwd {
        Some(c) => match dunce::canonicalize(c) {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("cannot access directory {}: {e}", c.display());
                if pre_json {
                    return Ok(crate::headless::usage_error(true, &msg));
                }
                eprintln!("mare: {msg}");
                return Ok(2);
            }
        },
        None => match std::env::current_dir() {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("cannot determine current working directory: {e} (use --cwd to specify one)");
                if pre_json {
                    return Ok(crate::headless::usage_error(true, &msg));
                }
                eprintln!("mare: {msg}");
                return Ok(2);
            }
        },
    };
    if let Some(cmd) = &cli.command
        && let Some(code) = commands::dispatch(cmd, &cli, &cwd, &cli_flags).await?
    {
        return Ok(code);
    }

    let mode = resolve_mode(&cli);
    let report_usage_for_mode = |err: &str| {
        if matches!(mode, Mode::Print | Mode::Json) {
            return crate::headless::usage_error(mode == Mode::Json, err);
        }
        eprintln!("mare: {err}");
        2
    };
    if cli.print && cli.mode.as_deref() == Some("rpc") {
        eprintln!("mare: --print cannot be used with --mode rpc");
        return Ok(2);
    }
    if cli.stream_deltas && mode != Mode::Json {
        return Ok(report_usage_for_mode("--stream-deltas requires --json or --mode json"));
    }
    if cli.fork_session && !cli.continue_ && cli.resume.is_none() {
        return Ok(report_usage_for_mode("--fork-session goes with -c or --resume"));
    }
    if (cli.web || cli.web_listen.is_some()) && mode != Mode::Rpc {
        return Ok(crate::headless::usage_error(
            mode == Mode::Json,
            "--web / --web-listen cannot be used with --mode text or --mode json",
        ));
    }
    let add_dirs = if cli.add_dir.is_empty() {
        Vec::new()
    } else if mode == Mode::Acp {
        eprintln!("mare: --add-dir does not apply to `mare acp` (use ACP `additionalDirectories` instead)");
        return Ok(2);
    } else {
        let report_usage = |err: &str| {
            if matches!(mode, Mode::Print | Mode::Json) {
                return crate::headless::usage_error(mode == Mode::Json, err);
            }
            eprintln!("mare: {err}");
            2
        };
        let dirs = match mare_binding::workspace::validate_additional_dirs(&cwd, &cli.add_dir) {
            Ok(dirs) => dirs,
            Err(err) => return Ok(report_usage(&err)),
        };
        let mut utf8_dirs = Vec::with_capacity(dirs.len());
        for dir in dirs {
            let Some(s) = dir.to_str() else {
                return Ok(report_usage(&format!("--add-dir path is not valid UTF-8: {}", dir.display())));
            };
            utf8_dirs.push(s.to_owned());
        }
        utf8_dirs
    };
    let (cfg, trust, trusted, no_plugins) = match build_cli_config_and_trust(&cli, &cwd, mode) {
        Ok(v) => v,
        Err(e) => {
            let msg = format!("{e:#}");
            if matches!(mode, Mode::Print | Mode::Json) {
                return Ok(crate::headless::usage_error(mode == Mode::Json, &msg));
            }
            return Err(e);
        }
    };
    // refresh the read-only runtime copy when the version changed — off the startup path
    // (blocking pool), since nothing in the first frame or first request needs it; in TUI mode
    // defer spawning until after the first frame so ~200 file writes never contend with startup
    // (especially under Windows Defender real-time scanning).
    if mode != Mode::Tui {
        tokio::task::spawn_blocking(|| {
            if let Err(e) = mare_plugin::runtime::ensure() {
                tracing::warn!("runtime dir: {e}");
            }
        });
    }

    let output_schema = match load_output_schema(&cli, &cwd, mode) {
        Ok(s) => s,
        Err(code) => return Ok(code),
    };
    let deadline =
        matches!(mode, Mode::Print | Mode::Json).then(|| cli.timeout.map(|d| std::time::Instant::now() + d)).flatten();
    let prompt = match resolve_prompt(&cli, &cwd, mode, deadline).await {
        Ok(p) => p,
        Err(code) => return Ok(code),
    };
    let opts = build_host_options(&cli, &cwd, mode, &cfg, &trust, trusted, no_plugins, &prompt, &add_dirs, cli_flags);
    run_mode(mode, &cli, opts, prompt, output_schema, deadline).await
}

fn managed_worker_threads() -> usize {
    std::thread::available_parallelism().map(|n| n.get().clamp(2, 4)).unwrap_or(2)
}

fn use_multi_thread_runtime(cli: &Cli) -> bool {
    cli.command.is_none() && resolve_mode(cli) == Mode::Rpc
}

fn resolve_mode(cli: &Cli) -> Mode {
    if matches!(cli.command, Some(Cmd::Acp)) {
        return Mode::Acp;
    }
    match (cli.mode.as_deref(), cli.json, cli.print) {
        (Some("rpc"), _, _) => Mode::Rpc,
        _ if cli.rpc => Mode::Rpc,
        (Some("json"), _, _) | (_, true, _) => Mode::Json,
        (Some("text"), _, _) | (_, _, true) => Mode::Print,
        _ if cli.web || cli.web_listen.is_some() => Mode::Rpc,
        _ if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() => Mode::Print,
        _ => Mode::Tui,
    }
}

pub(crate) fn write_startuptime(path: Option<&Path>) {
    let Some(path) = path else {
        return;
    };
    mare_shared::profile::mark("host ready");
    mare_shared::profile::disable_lua_sampling();
    if let Err(e) = std::fs::write(path, mare_shared::profile::render()) {
        eprintln!("mare: failed to write startup timing {}: {e}", path.display());
    }
}

pub(crate) fn build_cli_config_and_trust(
    cli: &Cli,
    cwd: &Path,
    mode: Mode,
) -> Result<(Config, mare_config::trust::Trust, bool, bool)> {
    // Project trust (asks once, interactive modes only), then init.lua (+ trusted .mare/init.lua).
    let no_plugins = cli.clean;
    let cli_trust = if cli.trust {
        Some(true)
    } else if cli.no_trust {
        Some(false)
    } else {
        None
    };
    // CLI overrides; the host runs init.lua itself and merges these on top
    let mut cfg = Config::default();
    commands::apply_set_overrides(&mut cfg, &cli.set);
    mare_shared::profile::mark("before trust");
    // the global default as known before init.lua (--set, MARE_TRUST_DEFAULT, state.json); the
    // plugin layer and an init.lua default settle the rest once the host runs (settle_trust)
    let trust_default = mare_config::trust::DefaultTrust::before_config(&cfg.value).map_err(anyhow::Error::msg)?;
    let trust = mare_config::trust::resolve_with_default(cwd, mode == Mode::Tui, cli_trust, trust_default);
    mare_shared::profile::mark("trust resolved");
    let trusted = !no_plugins && trust.trusted;
    if let Some(m) = &cli.model {
        cfg.value["model"] = serde_json::Value::String(m.clone());
    }
    if let Some(e) = &cli.effort {
        cfg.value["effort"] = serde_json::Value::String(e.clone());
    }
    if let Some(t) = &cli.tools {
        let enabled: Vec<String> = t.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        cfg.value["tools_enabled"] = serde_json::json!(enabled);
    }
    if !cli.exclude_tools.is_empty() {
        let excluded: Vec<String> =
            cli.exclude_tools.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        if !excluded.is_empty() {
            cfg.value["tools_excluded"] = serde_json::json!(excluded);
        }
    }
    if let Some(n) = cli.max_turns {
        cfg.set_dotted("plugins.agent.max_turns", serde_json::json!(n));
    }
    if let Some(a) = &cli.append_system_prompt {
        cfg.set_dotted("plugins.context.append", serde_json::Value::String(a.clone()));
    }
    if cli.yolo {
        cfg.set_dotted("plugins.permissions.preset", serde_json::Value::String("full-access".into()));
    } else if let Some(p) = &cli.permission {
        cfg.set_dotted("plugins.permissions.preset", serde_json::Value::String(p.clone()));
    }
    if let Some(ap) = &cli.approval_policy {
        cfg.set_dotted("plugins.approvals.policy", serde_json::Value::String(ap.clone()));
    }
    if cli.no_alt_screen {
        cfg.set_dotted("terminal.alternate_screen", serde_json::Value::String("never".into()));
    }
    Ok((cfg, trust, trusted, no_plugins))
}

fn load_output_schema(cli: &Cli, cwd: &Path, mode: Mode) -> std::result::Result<Option<serde_json::Value>, i32> {
    let headless_json = mode == Mode::Json;
    // --timeout and --output-schema bound headless runs only (clap already refuses them with --rpc)
    if cli.timeout.is_some() && !matches!(mode, Mode::Print | Mode::Json) {
        eprintln!("mare: --timeout only applies to headless runs (-p / --json)");
        return Err(2);
    }
    if cli.output_schema.is_some() && !matches!(mode, Mode::Print | Mode::Json) {
        eprintln!("mare: --output-schema only applies to headless runs (-p / --json)");
        return Err(2);
    }
    let Some(path) = &cli.output_schema else {
        return Ok(None);
    };
    let resolved = cwd.join(path);
    let raw = std::fs::read_to_string(&resolved).map_err(|e| {
        crate::headless::usage_error(headless_json, &format!("reading --output-schema {}: {e}", path.display()))
    })?;
    let parsed: serde_json::Value = serde_json::from_str(mare_shared::strip_utf8_bom(&raw)).map_err(|e| {
        crate::headless::usage_error(headless_json, &format!("invalid JSON in --output-schema {}: {e}", path.display()))
    })?;
    mare_shared::schema::OutputSchema::compile(parsed.clone()).map_err(|e| {
        crate::headless::usage_error(
            headless_json,
            &format!("invalid schema in --output-schema {}: {e}", path.display()),
        )
    })?;
    Ok(Some(parsed))
}

async fn resolve_prompt(
    cli: &Cli,
    cwd: &Path,
    mode: Mode,
    deadline: Option<std::time::Instant>,
) -> std::result::Result<String, i32> {
    if !matches!(mode, Mode::Print | Mode::Json) {
        return Ok(join_prompt_args(&cli.prompt, cwd));
    }
    let headless_json = mode == Mode::Json;
    let report_err = |err: StdinError| match err {
        StdinError::Usage(msg) => crate::headless::usage_error(headless_json, &msg),
        StdinError::Timeout => crate::headless::timeout_error(headless_json, "--timeout reached while reading stdin"),
    };
    // `-` (or no prompt with piped stdin) reads the prompt from stdin; a prompt argument
    // gets piped stdin appended as <stdin>…</stdin>
    let dash = cli.prompt.len() == 1 && cli.prompt[0] == "-";
    let args: &[String] = if dash { &[] } else { &cli.prompt };
    let mut prompt = join_prompt_args(args, cwd);
    let piped = !std::io::stdin().is_terminal();
    if dash || (prompt.is_empty() && piped && !cli.continue_) {
        match read_stdin_prompt(deadline).await {
            Ok(s) if !s.trim().is_empty() => prompt = s,
            Ok(_) => return Err(crate::headless::usage_error(headless_json, "no prompt provided via stdin")),
            Err(e) => return Err(report_err(e)),
        }
    } else if piped && (!prompt.is_empty() || cli.continue_) {
        match read_stdin_prompt(deadline).await {
            Ok(s) if !s.trim().is_empty() => {
                prompt = if prompt.is_empty() { s } else { prompt_with_stdin(&prompt, &s) };
            }
            Ok(_) => {}
            Err(e) => return Err(report_err(e)),
        }
    }
    Ok(prompt)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_host_options(
    cli: &Cli,
    cwd: &Path,
    mode: Mode,
    cfg: &Config,
    trust: &mare_config::trust::Trust,
    trusted: bool,
    no_plugins: bool,
    prompt: &str,
    add_dirs: &[String],
    cli_flags: serde_json::Map<String, serde_json::Value>,
) -> HostOptions {
    let mut args = serde_json::json!({
        "continue": cli.continue_,
        "resume": cli.resume,
        "all": cli.all,
        "fork_session": cli.fork_session,
        "session_id": cli.session_id,
        "agent": cli.agent,
        "model": cli.model,
        "effort": cli.effort,
        "name": cli.name,
        "no_session": cli.no_session,
        "prompt": prompt,
        // "trusted" | "untrusted" | "undecided": context labels AGENTS.md of untrusted projects
        "trust": trust.state(),
        "approve_mcps": cli.approve_mcps,
        // the TUI asks with an overlay after its first frame (then loads them, if trusted)
        "trust_pending": !no_plugins && trust.source == mare_config::trust::Source::Pending,
        // what decided (Host::settle_trust: plugins and the init.lua default may still decide)
        "trust_source": trust_source(trust.source),
        "flags": cli_flags,
    });
    if !add_dirs.is_empty() {
        args["add_dirs"] = serde_json::json!(add_dirs);
    }
    let mut cli_flag_paths: Vec<&'static str> = Vec::new();
    if cli.effort.is_some() {
        cli_flag_paths.push("effort");
    }
    if cli.model.is_some() {
        cli_flag_paths.push("model");
    }
    if cli.yolo || cli.permission.is_some() {
        cli_flag_paths.push("plugins.permissions.preset");
    }
    if cli.approval_policy.is_some() {
        cli_flag_paths.push("plugins.approvals.policy");
    }
    if cli.no_alt_screen {
        cli_flag_paths.push("terminal.alternate_screen");
    }
    if !cli_flag_paths.is_empty() {
        args["cli_flag_paths"] = serde_json::json!(cli_flag_paths);
    }
    HostOptions {
        cwd: cwd.to_path_buf(),
        mode,
        config: cfg.value.clone(),
        load_init: !no_plugins,
        project_trusted: trusted,
        args,
        no_user_plugins: no_plugins,
    }
}

fn remaining_deadline(deadline: Option<std::time::Instant>) -> std::result::Result<Option<std::time::Duration>, ()> {
    match deadline {
        None => Ok(None),
        Some(dl) => {
            let rem = dl.saturating_duration_since(std::time::Instant::now());
            if rem.is_zero() { Err(()) } else { Ok(Some(rem)) }
        }
    }
}

async fn run_before_deadline<T>(
    deadline: Option<std::time::Instant>,
    fut: impl std::future::Future<Output = T>,
) -> std::result::Result<T, ()> {
    match remaining_deadline(deadline)? {
        None => Ok(fut.await),
        Some(rem) => tokio::time::timeout(rem, fut).await.map_err(|_| ()),
    }
}

async fn shutdown_headless_startup_timeout(host: &Host, json: bool) -> i32 {
    crate::signals::begin_forceable_shutdown(crate::headless::Outcome::Timeout.code());
    crate::signals::set_shutdown_stage(crate::signals::ShutdownStage::HostShutdown);
    host.shutdown().await;
    crate::signals::set_shutdown_stage(crate::signals::ShutdownStage::RuntimeDrain);
    crate::headless::timeout_error(json, "--timeout reached during host startup")
}

async fn run_mode(
    mode: Mode,
    cli: &Cli,
    opts: HostOptions,
    prompt: String,
    output_schema: Option<serde_json::Value>,
    deadline: Option<std::time::Instant>,
) -> Result<i32> {
    match mode {
        Mode::Tui if cli.profile_startup => {
            let explicit = cli.startuptime.clone();
            let file = explicit.clone().unwrap_or_else(|| {
                std::env::temp_dir().join(format!("mare-profile-startup-{}.txt", std::process::id()))
            });
            // SAFETY: single-threaded here, before the TUI starts
            unsafe { std::env::set_var("MARE_PROFILE_STARTUP_EXIT", "1") };
            let code = crate::app::run(opts, None, Some(file.clone()), cli.strict_config).await?;
            if code == 0 {
                match std::fs::read_to_string(&file) {
                    Ok(t) => signals::write_stdout_str(&t)?,
                    Err(e) => eprintln!("mare: no startup profile written: {e}"),
                }
            }
            if explicit.is_none() {
                let _ = std::fs::remove_file(&file);
            }
            Ok(code)
        }
        // TERM=dumb: no cursor movement at all — plain line-by-line text
        Mode::Tui if crate::plain::is_dumb(&|k| std::env::var(k).ok()) => {
            crate::plain::run(
                opts,
                if prompt.is_empty() { None } else { Some(prompt) },
                cli.strict_config,
                cli.startuptime.clone(),
            )
            .await
        }
        Mode::Tui => {
            crate::app::run(
                opts,
                if prompt.is_empty() { None } else { Some(prompt) },
                cli.startuptime.clone(),
                cli.strict_config,
            )
            .await
        }
        Mode::Print | Mode::Json => {
            let json = mode == Mode::Json;
            if json {
                detach_protocol_stdout();
            }
            if prompt.trim().is_empty() && !cli.continue_ {
                return Ok(crate::headless::usage_error(
                    json,
                    "no prompt given (with -c, an empty prompt continues an interrupted turn)",
                ));
            }
            // a host that can't start (init.lua, configuration) is a usage error: exit code 2
            let host = match run_before_deadline(deadline, Host::new_deferred(opts)).await {
                Ok(Ok(h)) => h,
                Ok(Err(e)) => return Ok(crate::headless::usage_error(json, &format!("{e:#}"))),
                Err(()) => {
                    return Ok(crate::headless::timeout_error(json, "--timeout reached during host startup"));
                }
            };
            if run_before_deadline(deadline, host.emit_app_ready()).await.is_err() {
                return Ok(shutdown_headless_startup_timeout(&host, json).await);
            }
            match run_before_deadline(deadline, prepare_non_tui_host(&host, cli.strict_config, cli.peer, Some(json)))
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(code)) => return Ok(code),
                Err(()) => {
                    return Ok(shutdown_headless_startup_timeout(&host, json).await);
                }
            }
            write_startuptime(cli.startuptime.as_deref());
            let remaining = match remaining_deadline(deadline) {
                Ok(rem) => rem,
                Err(()) => {
                    return Ok(shutdown_headless_startup_timeout(&host, json).await);
                }
            };
            crate::headless::run(host, prompt, json, cli.stream_deltas, remaining, output_schema).await
        }
        Mode::Rpc => {
            let run_stdio = cli.rpc || cli.mode.as_deref() == Some("rpc");
            if run_stdio {
                detach_protocol_stdout();
            }
            let mut opts = opts;
            if (cli.web || cli.web_listen.is_some()) && !run_stdio && !cli.clean && !cli.no_web_ui {
                opts.args["auto_web_ui"] = serde_json::Value::Bool(true);
            }
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.map_err(|e| anyhow::anyhow!("{e}"))?;
            if let Err(code) = prepare_non_tui_host(&rt.host, cli.strict_config, false, None).await {
                let _ = manager.shutdown_all().await;
                return Ok(code);
            }
            write_startuptime(cli.startuptime.as_deref());
            let rpc = crate::rpc::RpcRuntime::new(manager, opts, rt.host.clone(), Some(rt.session_id.clone()), true);
            if cli.peer {
                start_peer_manager(&rpc, &rt.host);
            }
            let cfg = rt.host.config();
            let mut web_server = if crate::web::should_start_webserver(&cfg, cli.web, cli.web_listen.as_deref()) {
                match crate::web::start_host_webserver(&rpc, &cfg, cli.web_listen.as_deref()).await {
                    Ok(srv) => {
                        tracing::info!(addr = %srv.addr, tls = srv.tls, "host webserver started");
                        Some(srv)
                    }
                    Err(msg) => {
                        eprintln!("mare: {msg}");
                        let _ = rpc.manager.shutdown_all().await;
                        rpc.run_peer_cleanup();
                        return Ok(2);
                    }
                }
            } else {
                None
            };
            let code = if run_stdio {
                crate::rpc::run_manager(rpc.clone()).await?
            } else {
                let mut sigint = crate::signals::Interrupts::listen(true);
                tokio::select! {
                    _ = crate::signals::terminate() => {}
                    _ = sigint.recv() => {}
                }
                if let Some(srv) = web_server.as_ref() {
                    srv.mark_shutting_down();
                }
                let _ = rpc.manager.shutdown_all_report().await;
                0
            };
            if let Some(srv) = web_server.as_mut() {
                srv.shutdown().await;
            }
            rpc.run_peer_cleanup();
            Ok(code)
        }
        Mode::Acp => {
            detach_protocol_stdout();
            crate::acp::run(opts, cli.strict_config, cli.startuptime.clone()).await
        }
        Mode::Child => unreachable!(),
    }
}

async fn prepare_non_tui_host(
    host: &std::sync::Arc<Host>,
    strict_config: bool,
    peer: bool,
    headless_json: Option<bool>,
) -> std::result::Result<(), i32> {
    let fail = |msg: String| match headless_json {
        Some(json) => crate::headless::usage_error(json, &msg),
        None => {
            eprintln!("mare: {msg}");
            2
        }
    };
    if strict_config {
        if let Some(msg) = strict_startup_error(host).await {
            host.shutdown().await;
            return Err(fail(msg));
        }
        return settle_non_tui_host(host, true, peer, &fail).await;
    }
    if let Err(msg) = report_config_warnings(host, false).await {
        host.shutdown().await;
        return Err(fail(msg));
    }
    // a broken init.lua: no UI to fix it from, so report it and stop
    if let Some(msg) = host.config_error() {
        host.shutdown().await;
        return Err(fail(msg));
    }
    report_plugin_warnings(host);
    settle_non_tui_host(host, false, peer, &fail).await
}

async fn settle_non_tui_host(
    host: &std::sync::Arc<Host>,
    strict_config: bool,
    peer: bool,
    fail: impl Fn(String) -> i32,
) -> std::result::Result<(), i32> {
    if let Err(e) = settle_headless_trust(host).await {
        host.shutdown().await;
        return Err(fail(format!("{e:#}")));
    }
    if strict_config && let Some(msg) = strict_startup_error(host).await {
        host.shutdown().await;
        return Err(fail(msg));
    }
    if peer {
        start_peer(host);
    }
    Ok(())
}

/// `mare.args.trust_source`: what decided project trust before the host started.
fn trust_source(s: mare_config::trust::Source) -> &'static str {
    use mare_config::trust::Source;
    match s {
        Source::Cli => "cli",
        Source::Saved | Source::Asked => "saved",
        Source::Default => "default",
        Source::Pending => "pending",
        Source::Undecided => "undecided",
        Source::NotNeeded => "none",
    }
}

/// Headless and RPC never ask: `trust/resolve` plugins and the configured
/// default may still decide; when nothing does, project resources stay unloaded, permissions fall
/// back to `untrusted_preset` (`read-only` by default), and stderr says why.
pub(crate) async fn settle_headless_trust(host: &std::sync::Arc<Host>) -> anyhow::Result<()> {
    if host.settle_trust().await? {
        let rr = mare_shared::project::resource_root(&host.cwd);
        let at = rr
            .root
            .as_deref()
            .filter(|r| *r != rr.start.as_path())
            .map(|r| format!(" at {}", r.display()))
            .unwrap_or_default();
        eprintln!(
            "mare: this folder has project resources (.mare/…, .agents/skills){at} that were not loaded: \
             it isn't trusted yet — pass --trust, or open mare here once and answer the trust question"
        );
    }
    if !host.is_project_trusted()
        && let Some(svc) = host.service_table("permissions")
        && let Ok(get_fn) = svc.get::<mlua::Function>("get")
        && let Ok(state) = get_fn.call_async::<mlua::Table>((&svc,)).await
        && let Ok(Some(live)) = state.get::<Option<String>>("preset")
    {
        let cfg = host.config();
        let configured =
            cfg.pointer("/plugins/permissions/preset").and_then(serde_json::Value::as_str).unwrap_or("auto");
        if live != "off" && live != configured {
            let level = state.get::<Option<String>>("level").ok().flatten().unwrap_or_else(|| live.clone());
            eprintln!(
                "mare: this folder isn't trusted yet — permissions fell back from {configured} to {live} \
                 ({level} sandbox); pass --trust to trust it, or --permission {configured} / --yolo to override"
            );
        }
    }
    Ok(())
}

/// Largest stdin prompt (larger input is a usage error, not unbounded memory).
const MAX_STDIN_PROMPT: usize = 64 * 1024 * 1024;

enum StdinError {
    Usage(String),
    Timeout,
}

fn read_stdin_bytes() -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::io::stdin()
        .lock()
        .take((MAX_STDIN_PROMPT as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed to read the prompt from stdin: {e}"))?;
    Ok(bytes)
}

fn decode_stdin_bytes(bytes: Vec<u8>) -> Result<String, String> {
    if bytes.len() > MAX_STDIN_PROMPT {
        return Err(format!("stdin is larger than {} MiB", MAX_STDIN_PROMPT / (1024 * 1024)));
    }
    let bytes = mare_shared::strip_utf8_bom_bytes(&bytes);
    String::from_utf8(bytes.to_vec()).map_err(|e| {
        format!(
            "stdin is not valid UTF-8 (invalid byte at offset {}): pass text, or convert it first",
            e.utf8_error().valid_up_to()
        )
    })
}

/// Read the prompt from stdin to EOF (UTF-8, at most [`MAX_STDIN_PROMPT`]), bounded by `deadline`
/// when `--timeout` is set (`read_to_end` without a first-byte cutoff).
async fn read_stdin_prompt(deadline: Option<std::time::Instant>) -> Result<String, StdinError> {
    let bytes = match deadline {
        None => read_stdin_bytes().map_err(StdinError::Usage)?,
        Some(dl) => {
            let remaining = dl.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(StdinError::Timeout);
            }
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let _ = tx.send(read_stdin_bytes());
            });
            match tokio::time::timeout(remaining, rx).await {
                Ok(Ok(Ok(bytes))) => bytes,
                Ok(Ok(Err(e))) => return Err(StdinError::Usage(e)),
                Ok(Err(_)) => return Err(StdinError::Usage("failed to read the prompt from stdin".into())),
                Err(_) => return Err(StdinError::Timeout),
            }
        }
    };
    decode_stdin_bytes(bytes).map_err(StdinError::Usage)
}

/// A prompt argument plus piped stdin.
fn prompt_with_stdin(prompt: &str, stdin: &str) -> String {
    let mut out = format!("{prompt}\n\n<stdin>\n{stdin}");
    if !stdin.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("</stdin>");
    out
}

/// Check an invocation effort (`--effort` / `MARE_EFFORT`) against the model-aware parameter
/// resolution. Returns `(message, is_cli)` when the effort is unknown.
pub(crate) async fn invocation_effort_error(host: &Host) -> Option<(String, bool)> {
    host.config().get("effort").and_then(serde_json::Value::as_str)?;
    let llm = host.service_table("llm")?;
    let (Some(err), layer) = host
        .lua()
        .load(
            "local L = ...; local R = L:resolve_params()\n\
             local src = mare.config_sources and mare.config_sources().effort\n\
             return R and R.error, src and src.layer",
        )
        .set_name("@core/effort_check")
        .call_async::<(Option<String>, Option<String>)>(llm)
        .await
        .ok()?
    else {
        return None;
    };
    err.starts_with("unknown effort").then(|| (err, layer.as_deref() == Some("cli")))
}

/// Configuration warnings (unknown `mare.o.*` names, type errors, bad `MARE_*` values) go to
/// stderr in non-TUI modes; `--strict-config` turns them into a usage error (exit code 2) in all
/// modes including TUI.
pub(crate) async fn report_config_warnings(host: &Host, strict: bool) -> std::result::Result<(), String> {
    if let Some(theme) = host.service_table("theme")
        && let Ok(list_fn) = theme.get::<mlua::Function>("list")
    {
        let _ = list_fn.call_async::<mlua::Value>(theme).await;
    }
    let mut warnings = mare_shared::lua::core::config::warnings_from_lua(host.lua());
    // an invocation effort may name any level a model defines, so it is checked by the model-aware
    // parameter resolution rather than against a fixed list; an unknown `--effort` is a usage error
    if let Some((err, is_cli)) = invocation_effort_error(host).await {
        if is_cli {
            return Err(err);
        }
        warnings.push(err);
    }
    if warnings.is_empty() {
        return Ok(());
    }
    if strict {
        return Err(format!("configuration warnings (--strict-config): {}", warnings.join("; ")));
    }
    for w in &warnings {
        eprintln!("mare: config warning: {w}");
    }
    Ok(())
}

/// Under `--strict-config`, refuse startup on any configuration warning, config file error, or
/// plugin startup/setup failure (including non-blocking `apply()` failures).
pub(crate) async fn strict_startup_error(host: &Host) -> Option<String> {
    if let Err(msg) = report_config_warnings(host, true).await {
        return Some(msg);
    }
    if let Some(msg) = host.config_error() {
        return Some(msg);
    }
    let plugin_errs = host.plugin_startup_errors();
    (!plugin_errs.is_empty()).then(|| format!("configuration warnings (--strict-config): {}", plugin_errs.join("; ")))
}

/// Headless / RPC: plugins that failed at startup without blocking requests are
/// reported once on stderr; the run goes on without them.
pub(crate) fn report_plugin_warnings(host: &Host) {
    for w in host.plugin_warnings() {
        eprintln!("mare: warning: {w}");
    }
}

/// Serve the peer socket and register; a failure doesn't stop the session, but is
/// never silent — other sessions can't reach this one (on Windows, e.g., when another local user
/// holds its pipe's name): a notice in the TUI, stderr otherwise (stdout carries the protocol).
pub(crate) fn start_peer(host: &std::sync::Arc<Host>) {
    report_peer_start(host, crate::peer::start(host));
}

pub(crate) fn start_peer_manager(rpc: &std::rc::Rc<crate::rpc::RpcRuntime>, host: &std::sync::Arc<Host>) {
    report_peer_start(host, crate::peer::start_manager(rpc.clone(), host));
}

fn report_peer_start(host: &std::sync::Arc<Host>, result: Result<bool>) {
    let Err(e) = result else { return };
    let msg = format!("peer socket unavailable, other sessions can't reach this one: {e:#}");
    tracing::warn!("{msg}");
    let notify = || -> mlua::Result<()> {
        let ui = host.lua().globals().get::<mlua::Table>("mare")?.get::<mlua::Table>("ui")?;
        ui.get::<mlua::Function>("notify")?.call::<()>((msg.as_str(), "warning"))
    };
    if host.mode != Mode::Tui {
        eprintln!("mare: warning: {msg}");
    } else if let Err(e) = notify() {
        tracing::warn!("peer socket notice: {e}");
    }
}

/// Apply any staged standalone update at startup and re-exec the newly swapped binary.
fn maybe_relaunch_with_staged_update() {
    let applied = match mare_plugin::update::apply_staged_update() {
        Ok(Some(applied)) => applied,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!("staged update swap skipped: {e:#}");
            return;
        }
    };
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err =
            std::process::Command::new(&applied.exe_path).args(&args).env(mare_plugin::update::REEXEC_ENV, "1").exec();
        tracing::warn!("re-exec after staged update failed: {err}");
    }
    #[cfg(not(unix))]
    {
        match std::process::Command::new(&applied.exe_path)
            .args(&args)
            .env(mare_plugin::update::REEXEC_ENV, "1")
            .status()
        {
            Ok(status) => std::process::exit(status.code().unwrap_or(1)),
            Err(err) => tracing::warn!("re-exec after staged update failed: {err}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{join_prompt_args, quote_at_mention_path};

    #[test]
    fn unit_process_uses_nextest_private_home() {
        let home = std::path::PathBuf::from(std::env::var_os("MARE_HOME").expect("private MARE_HOME"));
        assert_eq!(std::env::var("MARE_NEXTEST_HOME_DEPTH").as_deref(), Ok("1"));
        assert!(mare_shared::paths::host_token_file().starts_with(home));
    }

    #[test]
    fn join_prompt_args_preserves_inline_mentions_and_quotes_real_space_paths() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(join_prompt_args(&["@a.txt summarize it".into()], dir.path()), "@a.txt summarize it");
        let spaced = dir.path().join("my file.txt");
        std::fs::write(&spaced, "ok").unwrap();
        let abs_arg = format!("@{}", spaced.display());
        assert_eq!(join_prompt_args(&[abs_arg], dir.path()), quote_at_mention_path(&spaced.display().to_string()));
        assert_eq!(join_prompt_args(&["@my file.txt".into()], dir.path()), "@\"my file.txt\"");

        // Paths containing double quotes use single quotes; paths containing both use escaped double quotes.
        assert_eq!(quote_at_mention_path("a \"dq\" file.txt"), "@'a \"dq\" file.txt'");
        assert_eq!(quote_at_mention_path("plain\"dq.txt"), "@'plain\"dq.txt'");
        assert_eq!(quote_at_mention_path("a 'sq' \"dq\".txt"), "@\"a 'sq' \\\"dq\\\".txt\"");

        // Backslashes (including literal trailing backslashes) must be escaped in all quoted forms.
        assert_eq!(quote_at_mention_path(r"dir name/foo\"), r#"@"dir name/foo\\""#);
        assert_eq!(quote_at_mention_path(r#"dir "dq"/foo\"#), r#"@'dir "dq"/foo\\'"#);
        assert_eq!(quote_at_mention_path(r#"mix 'sq' "dq"/foo\"#), r#"@"mix 'sq' \"dq\"/foo\\""#);

        #[cfg(unix)]
        {
            let dq = dir.path().join("a \"dq\" file.txt");
            std::fs::write(&dq, "ok").unwrap();
            assert_eq!(join_prompt_args(&["@a \"dq\" file.txt".into()], dir.path()), "@'a \"dq\" file.txt'");
            let dq_nospace = dir.path().join("plain\"dq.txt");
            std::fs::write(&dq_nospace, "ok").unwrap();
            assert_eq!(join_prompt_args(&["@plain\"dq.txt".into()], dir.path()), "@'plain\"dq.txt'");
            let both = dir.path().join("a 'sq' \"dq\".txt");
            std::fs::write(&both, "ok").unwrap();
            assert_eq!(join_prompt_args(&["@a 'sq' \"dq\".txt".into()], dir.path()), "@\"a 'sq' \\\"dq\\\".txt\"");

            let bs_dir = dir.path().join("dir name");
            std::fs::create_dir_all(&bs_dir).unwrap();
            std::fs::write(bs_dir.join(r"foo\"), "ok").unwrap();
            assert_eq!(join_prompt_args(&[r"@dir name/foo\".into()], dir.path()), r#"@"dir name/foo\\""#);

            let dq_bs_dir = dir.path().join(r#"dir "dq""#);
            std::fs::create_dir_all(&dq_bs_dir).unwrap();
            std::fs::write(dq_bs_dir.join(r"foo\"), "ok").unwrap();
            assert_eq!(join_prompt_args(&[r#"@dir "dq"/foo\"#.into()], dir.path()), r#"@'dir "dq"/foo\\'"#);
        }
    }

    #[test]
    fn managed_runtime_selection_uses_multi_thread_only_for_rpc_and_web() {
        use super::{managed_worker_threads, use_multi_thread_runtime};
        use crate::cli::parse_cli_with_discovery_from;

        let parse =
            |args: &[&str]| parse_cli_with_discovery_from(args.iter().copied(), |_, _, _| Vec::new()).unwrap().cli;
        assert!(use_multi_thread_runtime(&parse(&["mare", "--mode", "rpc"])));
        assert!(use_multi_thread_runtime(&parse(&["mare", "--rpc"])));
        assert!(use_multi_thread_runtime(&parse(&["mare", "--web"])));
        assert!(use_multi_thread_runtime(&parse(&["mare", "--web-listen", "127.0.0.1:0"])));

        assert!(!use_multi_thread_runtime(&parse(&["mare", "--print", "hi"])));
        assert!(!use_multi_thread_runtime(&parse(&["mare", "--json", "hi"])));
        assert!(!use_multi_thread_runtime(&parse(&["mare", "--mode", "text", "hi"])));
        assert!(!use_multi_thread_runtime(&parse(&["mare", "--mode", "json", "hi"])));
        assert!(!use_multi_thread_runtime(&parse(&["mare", "acp"])));
        assert!(!use_multi_thread_runtime(&parse(&["mare", "web", "url"])));

        let workers = managed_worker_threads();
        assert!((2..=4).contains(&workers), "unexpected worker count: {workers}");
    }
}
