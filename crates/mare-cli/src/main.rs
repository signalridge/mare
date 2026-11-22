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
mod web;

use mare_config::Config;
use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

use cli::{Cli, Cmd, parse_cli};
use diagnostics::{CrashGuard, init_logging, install_crash_hook};
pub(crate) use diagnostics::{TUI_ACTIVE, write_crash_report};

fn join_prompt_args(args: &[String], cwd: &std::path::Path) -> String {
    args.iter()
        .map(|a| {
            if let Some(p) = a.strip_prefix('@')
                && p.chars().any(char::is_whitespace)
                && !p.starts_with('"')
                && !p.starts_with('\'')
                && std::fs::symlink_metadata(cwd.join(p)).is_ok()
            {
                format!("@\"{p}\"")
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
    mare_shared::ui::install_hooks(mare_tui::hooks());
    mare_shared::profile::start();
    // Actor model: the main Lua VM is owned by this single-threaded runtime; everything that
    // touches Lua runs on its LocalSet. Blocking work goes to the blocking pool.
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    let pre = cli::pre_scan_args(std::env::args_os());
    let flag_specs = if pre.skip_discovery {
        vec![]
    } else {
        let pre_cwd = pre
            .cwd
            .as_deref()
            .and_then(|p| dunce::canonicalize(p).ok())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        local.block_on(&rt, mare_host::discover_cli_flags(&pre_cwd, pre.no_plugins, pre.cli_trust))
    };
    let parsed = parse_cli(&flag_specs);
    mare_shared::profile::mark("cli parsed");
    init_logging();
    mare_shared::profile::mark("logging");
    install_crash_hook();
    let _crash = CrashGuard;
    let code = local.block_on(&rt, run(parsed.cli, parsed.flags))?;
    rt.shutdown_timeout(std::time::Duration::from_millis(200));
    signals::finish_process(code);
}

async fn run(cli: Cli, cli_flags: serde_json::Map<String, serde_json::Value>) -> Result<i32> {
    signals::install_forceable_shutdown()?;
    let cwd = match &cli.cwd {
        Some(c) => dunce::canonicalize(c)?,
        None => std::env::current_dir()?,
    };
    if let Some(cmd) = &cli.command
        && let Some(code) = commands::dispatch(cmd, &cli, &cwd).await?
    {
        return Ok(code);
    }

    let mode = resolve_mode(&cli);
    let (cfg, trust, trusted, no_plugins) = build_cli_config_and_trust(&cli, &cwd, mode)?;
    // refresh the read-only runtime copy when the version changed — off the startup path
    // (blocking pool), since nothing in the first frame or first request needs it
    tokio::task::spawn_blocking(|| {
        if let Err(e) = mare_plugin::runtime::ensure() {
            tracing::warn!("runtime dir: {e}");
        }
    });

    let output_schema = match load_output_schema(&cli, &cwd, mode) {
        Ok(s) => s,
        Err(code) => return Ok(code),
    };
    let prompt = match resolve_prompt(&cli, &cwd, mode) {
        Ok(p) => p,
        Err(code) => return Ok(code),
    };
    let opts = build_host_options(&cli, &cwd, mode, &cfg, &trust, trusted, no_plugins, &prompt, cli_flags);
    run_mode(mode, &cli, opts, prompt, output_schema).await
}

fn resolve_mode(cli: &Cli) -> Mode {
    if matches!(cli.command, Some(Cmd::Acp)) {
        return Mode::Acp;
    }
    match (cli.mode.as_deref(), cli.json, cli.print) {
        (Some("rpc"), _, _) => Mode::Rpc,
        _ if cli.rpc => Mode::Rpc,
        (Some("json"), _, _) | (_, true, _) => Mode::Json,
        (_, _, true) => Mode::Print,
        _ if cli.web || cli.web_listen.is_some() => Mode::Rpc,
        _ if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() => Mode::Print,
        _ => Mode::Tui,
    }
}

pub(crate) fn build_cli_config_and_trust(
    cli: &Cli,
    cwd: &Path,
    mode: Mode,
) -> Result<(Config, mare_config::trust::Trust, bool, bool)> {
    // Project trust (asks once, interactive modes only), then init.lua (+ trusted .mare/init.lua).
    let no_plugins = cli.no_plugins || cli.clean;
    let cli_trust = if cli.approve {
        Some(true)
    } else if cli.no_approve {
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
        cfg.value["tools_enabled"] = serde_json::json!(t);
    }
    if let Some(n) = cli.max_turns {
        cfg.set_dotted("plugins.agent.max_turns", serde_json::json!(n.max(1)));
    }
    if let Some(a) = &cli.append_system_prompt {
        cfg.set_dotted("plugins.context.append", serde_json::Value::String(a.clone()));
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
    let parsed: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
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

fn resolve_prompt(cli: &Cli, cwd: &Path, mode: Mode) -> std::result::Result<String, i32> {
    if !matches!(mode, Mode::Print | Mode::Json) {
        return Ok(join_prompt_args(&cli.prompt, cwd));
    }
    let headless_json = mode == Mode::Json;
    // `-` (or no prompt with piped stdin) reads the prompt from stdin; a prompt argument
    // gets piped stdin appended as <stdin>…</stdin> (Codex exec/src/lib.rs:1900-1952)
    let dash = cli.prompt.len() == 1 && cli.prompt[0] == "-";
    let args: &[String] = if dash { &[] } else { &cli.prompt };
    let mut prompt = join_prompt_args(args, cwd);
    let piped = !std::io::stdin().is_terminal();
    if dash || (prompt.is_empty() && piped && !cli.continue_) {
        match read_stdin_prompt(None) {
            Ok(Some(s)) if !s.trim().is_empty() => prompt = s,
            Ok(_) => return Err(crate::headless::usage_error(headless_json, "no prompt provided via stdin")),
            Err(e) => return Err(crate::headless::usage_error(headless_json, &e)),
        }
    } else if piped && !prompt.is_empty() {
        match read_stdin_prompt(Some(STDIN_FIRST_BYTE_WAIT)) {
            Ok(Some(s)) if !s.trim().is_empty() => prompt = prompt_with_stdin(&prompt, &s),
            Ok(_) => {}
            Err(e) => return Err(crate::headless::usage_error(headless_json, &e)),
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
    cli_flags: serde_json::Map<String, serde_json::Value>,
) -> HostOptions {
    let args = serde_json::json!({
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
        "permission": if cli.yolo { Some("full-access".to_string()) } else { cli.permission.clone() },
        "approval_policy": cli.approval_policy,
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

async fn run_mode(
    mode: Mode,
    cli: &Cli,
    opts: HostOptions,
    prompt: String,
    output_schema: Option<serde_json::Value>,
) -> Result<i32> {
    match mode {
        Mode::Tui if cli.profile_startup => {
            let file = std::env::temp_dir().join(format!("mare-profile-startup-{}.txt", std::process::id()));
            // SAFETY: single-threaded here, before the TUI starts
            unsafe { std::env::set_var("MARE_PROFILE_STARTUP_EXIT", "1") };
            let code = crate::app::run(opts, None, Some(file.clone())).await?;
            match std::fs::read_to_string(&file) {
                Ok(t) => print!("{t}"),
                Err(e) => eprintln!("mare: no startup profile written: {e}"),
            }
            let _ = std::fs::remove_file(&file);
            Ok(code)
        }
        // TERM=dumb: no cursor movement at all — plain line-by-line text (SPEC §6.5)
        Mode::Tui if crate::plain::is_dumb(&|k| std::env::var(k).ok()) => {
            crate::plain::run(opts, if prompt.is_empty() { None } else { Some(prompt) }).await
        }
        Mode::Tui => {
            crate::app::run(opts, if prompt.is_empty() { None } else { Some(prompt) }, cli.startuptime.clone()).await
        }
        Mode::Print | Mode::Json => {
            let json = mode == Mode::Json;
            if prompt.trim().is_empty() && !cli.continue_ {
                return Ok(crate::headless::usage_error(
                    json,
                    "no prompt given (with -c, an empty prompt continues an interrupted turn)",
                ));
            }
            // a host that can't start (init.lua, configuration) is a usage error: exit code 2
            let host = match Host::new(opts).await {
                Ok(h) => h,
                Err(e) => return Ok(crate::headless::usage_error(json, &format!("{e:#}"))),
            };
            if let Err(code) = prepare_non_tui_host(&host, cli.strict_config, cli.peer, Some(json)).await {
                return Ok(code);
            }
            crate::headless::run(host, prompt, json, cli.stream_deltas, cli.timeout, output_schema).await
        }
        Mode::Rpc => {
            let manager = mare_host::HostManager::new();
            let rt = manager.create_session(opts.clone()).await.map_err(|e| anyhow::anyhow!("{e}"))?;
            if let Err(code) = prepare_non_tui_host(&rt.host, cli.strict_config, false, None).await {
                let _ = manager.shutdown_all().await;
                return Ok(code);
            }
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
                        return Ok(2);
                    }
                }
            } else {
                None
            };
            let run_stdio = cli.rpc || cli.mode.as_deref() == Some("rpc");
            let code = if run_stdio {
                crate::rpc::run_manager(rpc.clone()).await?
            } else {
                tokio::select! {
                    _ = crate::signals::terminate() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
                let _ = rpc.manager.shutdown_all_report().await;
                0
            };
            if let Some(srv) = web_server.as_mut() {
                srv.shutdown().await;
            }
            Ok(code)
        }
        Mode::Acp => crate::acp::run(opts, cli.strict_config).await,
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
    if let Err(msg) = report_config_warnings(host, strict_config) {
        host.shutdown().await;
        return Err(fail(msg));
    }
    // a broken init.lua: no UI to fix it from, so report it and stop (SPEC §3.6)
    if let Some(msg) = host.config_error() {
        host.shutdown().await;
        return Err(fail(msg));
    }
    report_plugin_warnings(host);
    if let Err(e) = settle_headless_trust(host).await {
        host.shutdown().await;
        return Err(fail(format!("{e:#}")));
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

/// Headless and RPC never ask (SPEC §3.3 part four): `trust/resolve` plugins and the configured
/// default may still decide; when nothing does, the project resources stay unloaded and stderr
/// says why.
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
             it isn't trusted yet — pass --approve, or open mare here once and answer the trust question"
        );
    }
    Ok(())
}

/// With a prompt argument, piped stdin is only appended when its first byte (or EOF) arrives
/// within this long: an inherited pipe that never closes must not hang the run.
const STDIN_FIRST_BYTE_WAIT: std::time::Duration = std::time::Duration::from_millis(1000);
/// Largest stdin prompt (larger input is a usage error, not unbounded memory).
const MAX_STDIN_PROMPT: usize = 64 * 1024 * 1024;

/// Read the prompt from stdin (UTF-8, at most [`MAX_STDIN_PROMPT`]). `first_byte_wait`: give
/// up (`Ok(None)`, stdin ignored) when nothing — not even EOF — arrives within it.
fn read_stdin_prompt(first_byte_wait: Option<std::time::Duration>) -> Result<Option<String>, String> {
    use std::io::Read;
    let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<Vec<u8>>>();
    let (first_tx, first_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = vec![0u8; 64 * 1024];
        let mut out = Vec::new();
        let mut first = Some(first_tx);
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Some(f) = first.take() {
                        let _ = f.send(());
                    }
                    out.extend_from_slice(&buf[..n]);
                    if out.len() > MAX_STDIN_PROMPT {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            }
        }
        drop(first);
        let _ = tx.send(Ok(out));
    });
    if let Some(wait) = first_byte_wait {
        // Ok: data arrived; Disconnected: EOF (or an error) before any data
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = first_rx.recv_timeout(wait) {
            tracing::info!("stdin: nothing arrived within {wait:?}; not appending it to the prompt");
            return Ok(None);
        }
    }
    let bytes = match rx.recv() {
        Ok(Ok(b)) => b,
        Ok(Err(e)) => return Err(format!("failed to read the prompt from stdin: {e}")),
        Err(_) => return Err("failed to read the prompt from stdin".into()),
    };
    if bytes.len() > MAX_STDIN_PROMPT {
        return Err(format!("stdin is larger than {} MiB", MAX_STDIN_PROMPT / (1024 * 1024)));
    }
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    String::from_utf8(bytes.to_vec()).map(Some).map_err(|e| {
        format!(
            "stdin is not valid UTF-8 (invalid byte at offset {}): pass text, or convert it first",
            e.utf8_error().valid_up_to()
        )
    })
}

/// A prompt argument plus piped stdin (Codex `prompt_with_stdin_context`, Apache-2.0).
fn prompt_with_stdin(prompt: &str, stdin: &str) -> String {
    let mut out = format!("{prompt}\n\n<stdin>\n{stdin}");
    if !stdin.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("</stdin>");
    out
}

/// Headless / RPC: configuration warnings (unknown `mare.o.*` names, type errors, bad `MARE_*`
/// values) go to stderr, where scripts see them (Codex cli/src/main.rs config warnings);
/// `--strict-config` turns them into a usage error.
pub(crate) fn report_config_warnings(host: &Host, strict: bool) -> std::result::Result<(), String> {
    let mut warnings = mare_config::env_warnings();
    if let Ok(mare) = host.lua().globals().get::<mlua::Table>("mare")
        && let Ok(Some(w)) = mare.get::<Option<Vec<String>>>("_warnings")
    {
        warnings.extend(w);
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

/// Headless / RPC: plugins that failed at startup without blocking requests (SPEC §3.3) are
/// reported once on stderr; the run goes on without them.
pub(crate) fn report_plugin_warnings(host: &Host) {
    for w in host.plugin_warnings() {
        eprintln!("mare: warning: {w}");
    }
}

/// Serve the peer socket and register (SPEC §5.11); a failure doesn't stop the session, but is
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

#[cfg(test)]
mod tests {
    use super::join_prompt_args;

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
        assert_eq!(join_prompt_args(&[abs_arg], dir.path()), format!("@\"{}\"", spaced.display()));
        assert_eq!(join_prompt_args(&["@my file.txt".into()], dir.path()), "@\"my file.txt\"");
    }
}
