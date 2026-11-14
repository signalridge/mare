// Host setup installs process-wide network approval and environment state.
#[cfg(test)]
pub(crate) static HOST_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

use std::io::IsTerminal;

use anyhow::Result;

mod acp;
#[cfg(not(feature = "bench-system-allocator"))]
mod alloc;
mod app;
/// In-process TUI driver for the e2e tests (not a public API).
#[doc(hidden)]
pub use app::testkit;
#[cfg(unix)]
#[cfg(unix)]
mod askpass;
mod cli;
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
mod rpc;
mod sandbox_cmd;
mod signals;
mod startup_error;
mod terminal;

use mare_config::Config;
use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

use cli::{Cli, Cmd, McpCmd, ModelsCmd, PeerCmd, PkgCmd, RpcCmd, SandboxCmd, SessionCmd, parse_cli};
use diagnostics::{CrashGuard, init_logging, install_crash_hook};
pub(crate) use diagnostics::{TUI_ACTIVE, write_crash_report};

const MAX_ATTACHMENT_BYTES: u64 = 100 * 1024;
const MAX_TOTAL_ATTACHMENT_BYTES: u64 = 256 * 1024;

enum BoundedRead {
    Ok(String),
    TooLarge(u64),
}

/// Read at most `limit + 1` bytes from `file` so a file that grows after `metadata()` cannot cause
/// unbounded allocation, then validate UTF-8.
fn read_file_bounded(file: std::fs::File, limit: u64, size_hint: u64) -> Option<BoundedRead> {
    use std::io::Read;
    let mut buf = Vec::with_capacity(size_hint.min(limit).saturating_add(1) as usize);
    file.take(limit.saturating_add(1)).read_to_end(&mut buf).ok()?;
    let len = buf.len() as u64;
    if len > limit {
        return Some(BoundedRead::TooLarge(len));
    }
    let content = String::from_utf8(buf).ok()?;
    Some(BoundedRead::Ok(content))
}

fn expand_one_attachment(p: &str, cwd: &std::path::Path, remaining: &mut u64) -> Option<String> {
    let path = cwd.join(p);
    let is_image = matches!(
        path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp")
    );
    if is_image {
        return None;
    }
    let file = std::fs::File::open(&path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    if meta.len() > MAX_ATTACHMENT_BYTES {
        return Some(format!(
            "[@{p} not attached: {} bytes, over the {MAX_ATTACHMENT_BYTES}-byte limit per file — use the read tool if it is needed]",
            meta.len()
        ));
    }
    if meta.len() > *remaining {
        return Some(format!(
            "[@{p} not attached: the attachments of this message would exceed {MAX_TOTAL_ATTACHMENT_BYTES} bytes — use the read tool if it is needed]"
        ));
    }
    let limit = MAX_ATTACHMENT_BYTES.min(*remaining);
    let content = match read_file_bounded(file, limit, meta.len())? {
        BoundedRead::Ok(content) => content,
        BoundedRead::TooLarge(len) => {
            if len > MAX_ATTACHMENT_BYTES {
                return Some(format!(
                    "[@{p} not attached: {len} bytes, over the {MAX_ATTACHMENT_BYTES}-byte limit per file — use the read tool if it is needed]"
                ));
            }
            return Some(format!(
                "[@{p} not attached: the attachments of this message would exceed {MAX_TOTAL_ATTACHMENT_BYTES} bytes — use the read tool if it is needed]"
            ));
        }
    };
    *remaining -= content.len() as u64;
    Some(format!("<file path=\"{p}\">\n{content}\n</file>"))
}

/// `@path` prompt arguments: text files within size limits are attached inline; oversized files
/// emit a skip note; anything else stays as written.
fn expand_attachments(args: &[String], cwd: &std::path::Path) -> String {
    let mut text = vec![];
    let mut files = vec![];
    let mut remaining = MAX_TOTAL_ATTACHMENT_BYTES;
    for a in args {
        if let Some(p) = a.strip_prefix('@')
            && let Some(block) = expand_one_attachment(p, cwd, &mut remaining)
        {
            files.push(block);
            continue;
        }
        text.push(a.clone());
    }
    let mut out = text.join(" ");
    if !files.is_empty() {
        out = format!("{out}\n\n{}", files.join("\n\n"));
    }
    out
}

/// The `mare` binary's entry point (`src/bin/mare.rs` calls this).
pub fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some(mare_binding::sandbox::WORKER_ARG) {
        hardening::apply();
        return mare_binding::sandbox::worker_main();
    }
    // `mare __sandbox-exec …`: the Windows sandbox runner (spawned in place of a confined
    // command, like sandbox-exec / bwrap) — no runtime, no config, just start and mirror the child
    if std::env::args().nth(1).as_deref() == Some(mare_binding::winsandbox::RUNNER_ARG) {
        let args: Vec<String> = std::env::args().skip(2).collect();
        mare_binding::platform::exit(mare_binding::winsandbox::runner_main(&args));
    }
    // `mare __netns-proxy …`: inside bubblewrap's network namespace, the loopback bridge to the
    // sandbox proxy, then the confined command (Linux `net_proxy`)
    #[cfg(target_os = "linux")]
    if std::env::args().nth(1).as_deref() == Some(mare_binding::ossandbox::NETNS_ARG) {
        let args: Vec<String> = std::env::args().skip(2).collect();
        mare_binding::platform::exit(mare_binding::ossandbox::netns_main(&args));
    }
    // `mare __sandbox-selftest …`: the enhanced tier's self-test, run inside the sandbox
    if std::env::args().nth(1).as_deref() == Some(mare_binding::winsandbox_user::SELFTEST_ARG) {
        let args: Vec<String> = std::env::args().skip(2).collect();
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
    let apply_overrides = |cfg: &mut Config| {
        for (k, v) in &cli.set {
            cfg.set_dotted(k, v.clone());
        }
    };

    if let Some(cmd) = &cli.command {
        match cmd {
            Cmd::Pkg { action } => {
                let mut cfg = mare_plugin::config_load::load(&cwd, false).await?;
                apply_overrides(&mut cfg);
                // off the runtime thread; Ctrl-C stops git (SPEC §3.3: cancellable)
                let (v, name) = (cfg.value, if let PkgCmd::Upgrade { name } = action { name.clone() } else { None });
                let op: fn(&serde_json::Value, Option<&str>, mare_pkg::Log) -> anyhow::Result<()> = match action {
                    PkgCmd::Sync => |c, _, l| mare_pkg::sync(c, l),
                    PkgCmd::Upgrade { .. } => |c, n, l| mare_pkg::upgrade(c, n, l),
                    PkgCmd::Restore => |c, _, l| mare_pkg::restore(c, l),
                    PkgCmd::List => |c, _, l| mare_pkg::list(c, l),
                    PkgCmd::Clean => |c, _, l| mare_pkg::remove_unused(c, l),
                };
                mare_plugin::pkg_binding::run_cli(move |log| op(&v, name.as_deref(), log)).await?;
                return Ok(0);
            }
            Cmd::Trust { revoke } => {
                mare_config::trust::set(&cwd, !revoke)?;
                println!("{} {}", if *revoke { "untrusted" } else { "trusted" }, cwd.display());
                return Ok(0);
            }
            Cmd::Session { action: SessionCmd::New } => return session_new(&cwd, cli.name.clone()).await,
            Cmd::Runtime => {
                println!("{}", mare_plugin::runtime::ensure()?.display());
                return Ok(0);
            }
            Cmd::Init => {
                for l in mare_plugin::runtime::init()? {
                    println!("{l}");
                }
                return Ok(0);
            }
            Cmd::Doctor { fix, json } => {
                let trusted = mare_config::trust::decision(&cwd).unwrap_or(false);
                return crate::doctor::run(&cwd, trusted, *fix, *json).await;
            }
            Cmd::Login { provider, with_api_key, device_auth } => {
                let req = if provider.as_deref() == Some("status") {
                    crate::login_cmd::Request::Status
                } else {
                    crate::login_cmd::Request::Login {
                        provider: provider.clone(),
                        with_api_key: *with_api_key,
                        device_auth: *device_auth,
                    }
                };
                return crate::login_cmd::run(&cwd, req).await;
            }
            Cmd::Logout { provider } => {
                return crate::login_cmd::run(&cwd, crate::login_cmd::Request::Logout(provider.clone())).await;
            }
            Cmd::Models { action: ModelsCmd::Refresh } => {
                return crate::login_cmd::run(&cwd, crate::login_cmd::Request::ModelsRefresh).await;
            }
            Cmd::Completion { shell } => {
                use clap::CommandFactory;
                clap_complete::generate(*shell, &mut Cli::command(), "mare", &mut std::io::stdout());
                return Ok(0);
            }
            Cmd::Sandbox { action } => {
                let cfg = mare_plugin::config_load::load(&cwd, false).await?;
                return Ok(match action {
                    SandboxCmd::Setup { remove, deny_read, no_default_deny_read } => {
                        crate::sandbox_cmd::setup(&cfg.value, *remove, deny_read, *no_default_deny_read)
                    }
                    SandboxCmd::Status { require_full } => crate::sandbox_cmd::status(*require_full),
                });
            }
            Cmd::Mcp { action } => {
                let (name, server) = match action {
                    McpCmd::List => ("list", None),
                    McpCmd::ListTools { server } => ("list-tools", Some(server.clone())),
                    McpCmd::Enable { server } => ("enable", Some(server.clone())),
                    McpCmd::Disable { server } => ("disable", Some(server.clone())),
                    McpCmd::Login { server } => ("login", Some(server.clone())),
                };
                let trusted = !cli.no_approve && (cli.approve || mare_config::trust::decision(&cwd).unwrap_or(false));
                return mcp_cli(&cwd, trusted, cli.approve_mcps, name, server).await;
            }
            Cmd::Peer { action: PeerCmd::Send { to, text } } => {
                return crate::peer::send_cli(to.as_deref(), text).await;
            }
            Cmd::Rpc { action: RpcCmd::Schema } => {
                print!("{}", mare_protocol::schema_text());
                return Ok(0);
            }
            Cmd::Askpass { prompt } => {
                #[cfg(unix)]
                return Ok(crate::askpass::client(prompt.clone()));
                #[cfg(not(unix))]
                {
                    // no sudo on Windows: nothing to answer
                    let _ = prompt;
                    eprintln!("mare askpass: only available on Unix");
                    return Ok(1);
                }
            }
            Cmd::Acp => {}
        }
    }

    let mode = if matches!(cli.command, Some(Cmd::Acp)) {
        Mode::Acp
    } else {
        match (cli.mode.as_deref(), cli.json, cli.print) {
            (Some("rpc"), _, _) => Mode::Rpc,
            _ if cli.rpc => Mode::Rpc,
            (Some("json"), _, _) | (_, true, _) => Mode::Json,
            (_, _, true) => Mode::Print,
            _ if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() => Mode::Print,
            _ => Mode::Tui,
        }
    };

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
    apply_overrides(&mut cfg);
    mare_shared::profile::mark("before trust");
    // the global default as known before init.lua (--set, MARE_TRUST_DEFAULT, state.json); the
    // plugin layer and an init.lua default settle the rest once the host runs (settle_trust)
    let trust_default = mare_config::trust::DefaultTrust::before_config(&cfg.value);
    let trust = mare_config::trust::resolve_with_default(&cwd, mode == Mode::Tui, cli_trust, trust_default);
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
    // refresh the read-only runtime copy when the version changed — off the startup path
    // (blocking pool), since nothing in the first frame or first request needs it
    tokio::task::spawn_blocking(|| {
        if let Err(e) = mare_plugin::runtime::ensure() {
            tracing::warn!("runtime dir: {e}");
        }
    });

    let headless_json = mode == Mode::Json;
    // --timeout and --output-schema bound headless runs only (clap already refuses them with --rpc)
    if cli.timeout.is_some() && !matches!(mode, Mode::Print | Mode::Json) {
        eprintln!("mare: --timeout only applies to headless runs (-p / --json)");
        return Ok(2);
    }
    if cli.output_schema.is_some() && !matches!(mode, Mode::Print | Mode::Json) {
        eprintln!("mare: --output-schema only applies to headless runs (-p / --json)");
        return Ok(2);
    }
    let output_schema = if let Some(path) = &cli.output_schema {
        let resolved = cwd.join(path);
        let raw = match std::fs::read_to_string(&resolved) {
            Ok(s) => s,
            Err(e) => {
                return Ok(crate::headless::usage_error(
                    headless_json,
                    &format!("reading --output-schema {}: {e}", path.display()),
                ));
            }
        };
        let parsed: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                return Ok(crate::headless::usage_error(
                    headless_json,
                    &format!("invalid JSON in --output-schema {}: {e}", path.display()),
                ));
            }
        };
        if let Err(e) = mare_shared::schema::OutputSchema::compile(parsed.clone()) {
            return Ok(crate::headless::usage_error(
                headless_json,
                &format!("invalid schema in --output-schema {}: {e}", path.display()),
            ));
        }
        Some(parsed)
    } else {
        None
    };
    let mut prompt;
    if matches!(mode, Mode::Print | Mode::Json) {
        // `-` (or no prompt with piped stdin) reads the prompt from stdin; a prompt argument
        // gets piped stdin appended as <stdin>…</stdin> (Codex exec/src/lib.rs:1900-1952)
        let dash = cli.prompt.len() == 1 && cli.prompt[0] == "-";
        let args: &[String] = if dash { &[] } else { &cli.prompt };
        prompt = expand_attachments(args, &cwd);
        let piped = !std::io::stdin().is_terminal();
        if dash || (prompt.is_empty() && piped && !cli.continue_) {
            match read_stdin_prompt(None) {
                Ok(Some(s)) if !s.trim().is_empty() => prompt = s,
                Ok(_) => return Ok(crate::headless::usage_error(headless_json, "no prompt provided via stdin")),
                Err(e) => return Ok(crate::headless::usage_error(headless_json, &e)),
            }
        } else if piped && !prompt.is_empty() {
            match read_stdin_prompt(Some(STDIN_FIRST_BYTE_WAIT)) {
                Ok(Some(s)) if !s.trim().is_empty() => prompt = prompt_with_stdin(&prompt, &s),
                Ok(_) => {}
                Err(e) => return Ok(crate::headless::usage_error(headless_json, &e)),
            }
        }
    } else {
        prompt = expand_attachments(&cli.prompt, &cwd);
    }

    let args = serde_json::json!({
        "continue": cli.continue_,
        "resume": cli.resume,
        "all": cli.all,
        "fork_session": cli.fork_session,
        "session_id": cli.session_id,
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
    let opts = HostOptions {
        cwd: cwd.clone(),
        mode,
        config: cfg.value.clone(),
        load_init: !no_plugins,
        project_trusted: trusted,
        args,
        no_user_plugins: no_plugins,
    };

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
            let timeout = cli.timeout;
            // a host that can't start (init.lua, configuration) is a usage error: exit code 2
            let host = match Host::new(opts).await {
                Ok(h) => h,
                Err(e) => return Ok(crate::headless::usage_error(json, &format!("{e:#}"))),
            };
            if let Err(msg) = report_config_warnings(&host, cli.strict_config) {
                host.shutdown().await;
                return Ok(crate::headless::usage_error(json, &msg));
            }
            // a broken init.lua: no UI to fix it from, so report it and stop (SPEC §3.6)
            if let Some(msg) = host.config_error() {
                host.shutdown().await;
                return Ok(crate::headless::usage_error(json, &msg));
            }
            report_plugin_warnings(&host);
            if let Err(e) = settle_headless_trust(&host).await {
                host.shutdown().await;
                return Ok(crate::headless::usage_error(json, &format!("{e:#}")));
            }
            if cli.peer {
                start_peer(&host);
            }
            crate::headless::run(host, prompt, json, cli.stream_deltas, timeout, output_schema).await
        }
        Mode::Rpc => {
            let host = Host::new(opts).await?;
            if let Err(msg) = report_config_warnings(&host, cli.strict_config) {
                host.shutdown().await;
                eprintln!("mare: {msg}");
                return Ok(2);
            }
            if let Some(msg) = host.config_error() {
                host.shutdown().await;
                eprintln!("mare: {msg}");
                return Ok(2);
            }
            report_plugin_warnings(&host);
            if let Err(e) = settle_headless_trust(&host).await {
                host.shutdown().await;
                eprintln!("mare: {e:#}");
                return Ok(2);
            }
            if cli.peer {
                start_peer(&host);
            }
            crate::rpc::run(host).await
        }
        Mode::Acp => crate::acp::run(opts, cli.strict_config).await,
        Mode::Child => unreachable!(),
    }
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
        eprintln!(
            "mare: this folder has project resources (.mare/…, .agents/skills) that were not loaded: \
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

/// `mare mcp …`: a headless host whose `mcp` plugin answers the `mcp/cli` event.
async fn mcp_cli(
    cwd: &std::path::Path,
    trusted: bool,
    approve: bool,
    action: &str,
    server: Option<String>,
) -> Result<i32> {
    let opts = HostOptions {
        cwd: cwd.to_path_buf(),
        mode: Mode::Print,
        config: serde_json::json!({}),
        load_init: true,
        project_trusted: trusted,
        args: serde_json::json!({ "no_session": true, "approve_mcps": approve }),
        no_user_plugins: false,
    };
    let host = Host::new(opts).await?;
    let lua = host.lua();
    let req = lua.create_table()?;
    req.set("action", action)?;
    req.set("server", server)?;
    req.set("lines", lua.create_table()?)?;
    req.set("code", 0)?;
    host.kernel.emit("mcp/cli", mlua::MultiValue::from_vec(vec![mlua::Value::Table(req.clone())])).await;
    let lines: mlua::Table = req.get("lines")?;
    if lines.raw_len() == 0 {
        println!("the mcp plugin is disabled");
    }
    for l in lines.sequence_values::<String>().flatten() {
        println!("{l}");
    }
    let code: i32 = req.get("code")?;
    host.shutdown().await;
    Ok(code)
}

/// `mare session new`: the session plugin creates the session file (header only) and indexes it;
/// its id goes to stdout (Cursor `create-chat`).
async fn session_new(cwd: &std::path::Path, name: Option<String>) -> Result<i32> {
    let opts = HostOptions {
        cwd: cwd.to_path_buf(),
        mode: Mode::Print,
        config: serde_json::json!({}),
        load_init: false,
        project_trusted: false,
        args: serde_json::json!({ "session_new": true, "name": name }),
        no_user_plugins: true,
    };
    let host = Host::new(opts).await?;
    let mut id = None;
    if let Some(s) = host.service_table("session")
        && let Ok(info) = s.get::<mlua::Function>("info")
        && let Ok(mlua::Value::Table(t)) = info.call_async::<mlua::Value>((s, mlua::Value::Nil)).await
        && t.get::<Option<String>>("path").ok().flatten().is_some()
    {
        id = t.get::<Option<String>>("id").ok().flatten();
    }
    host.shutdown().await;
    match id {
        Some(id) => {
            println!("{id}");
            Ok(0)
        }
        None => {
            eprintln!("mare: no session created (sessions are off?)");
            Ok(1)
        }
    }
}

/// Serve the peer socket and register (SPEC §5.11); a failure doesn't stop the session, but is
/// never silent — other sessions can't reach this one (on Windows, e.g., when another local user
/// holds its pipe's name): a notice in the TUI, stderr otherwise (stdout carries the protocol).
pub(crate) fn start_peer(host: &std::sync::Arc<Host>) {
    let Err(e) = crate::peer::start(host) else { return };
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
    use super::{BoundedRead, MAX_ATTACHMENT_BYTES, MAX_TOTAL_ATTACHMENT_BYTES, expand_attachments, read_file_bounded};

    #[test]
    fn read_file_bounded_rejects_oversized_without_unbounded_read() {
        let dir = tempfile::tempdir().unwrap();
        let exact = dir.path().join("exact.txt");
        let over = dir.path().join("over.txt");
        let bad_utf8 = dir.path().join("bad_utf8.bin");
        std::fs::write(&exact, "a".repeat(64)).unwrap();
        std::fs::write(&over, "b".repeat(4096)).unwrap();
        std::fs::write(&bad_utf8, [0xff, 0xfe, 0xfd]).unwrap();

        match read_file_bounded(std::fs::File::open(&exact).unwrap(), 64, 64) {
            Some(BoundedRead::Ok(s)) => assert_eq!(s.len(), 64),
            other => panic!("expected BoundedRead::Ok, got {}", other.is_some()),
        }

        // Even with a small size_hint (simulating file growth after metadata), reading stops at limit + 1.
        match read_file_bounded(std::fs::File::open(&over).unwrap(), 64, 16) {
            Some(BoundedRead::TooLarge(n)) => assert_eq!(n, 65),
            other => panic!("expected BoundedRead::TooLarge(65), got {}", other.is_some()),
        }

        assert!(read_file_bounded(std::fs::File::open(&bad_utf8).unwrap(), 64, 3).is_none());
    }

    #[test]
    fn expand_attachments_caps_per_file_and_total_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.txt");
        let big = dir.path().join("big.txt");
        std::fs::write(&small, "hello").unwrap();
        std::fs::write(&big, "x".repeat(MAX_ATTACHMENT_BYTES as usize + 1)).unwrap();

        let args = vec!["read".into(), "@small.txt".into(), "@big.txt".into(), "@missing.txt".into()];
        let out = expand_attachments(&args, dir.path());
        assert!(out.starts_with("read @missing.txt\n\n"), "{out}");
        assert!(out.contains("<file path=\"small.txt\">\nhello\n</file>"), "{out}");
        assert!(out.contains("[@big.txt not attached:"), "{out}");
        assert!(out.contains("over the 102400-byte limit per file"), "{out}");
        assert!(!out.contains(&"x".repeat(1000)), "oversized file must not be attached");

        let chunk = "y".repeat(MAX_ATTACHMENT_BYTES as usize);
        std::fs::write(dir.path().join("a.txt"), &chunk).unwrap();
        std::fs::write(dir.path().join("b.txt"), &chunk).unwrap();
        std::fs::write(dir.path().join("c.txt"), &chunk).unwrap();
        let out = expand_attachments(&["@a.txt".into(), "@b.txt".into(), "@c.txt".into()], dir.path());
        assert!(out.contains("<file path=\"a.txt\">"));
        assert!(out.contains("<file path=\"b.txt\">"));
        assert!(!out.contains("<file path=\"c.txt\">"));
        assert!(out.contains(&format!("exceed {MAX_TOTAL_ATTACHMENT_BYTES} bytes")), "{out}");
    }
}
