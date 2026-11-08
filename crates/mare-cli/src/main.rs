use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

mod acp;
mod app;
/// In-process TUI driver for the e2e tests (not a public API).
#[doc(hidden)]
pub use app::testkit;
#[cfg(unix)]
#[cfg(unix)]
mod askpass;
mod doctor;
mod hardening;
mod headless;
mod peer;
mod rpc;
mod sandbox_cmd;
mod signals;
mod terminal;

use mare_config::{Config, parse_override};
use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(all(feature = "jemalloc", not(feature = "mimalloc")))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[derive(Parser, Debug)]
#[command(name = "mare", version, about = "Terminal coding agent harness (Rust core, Lua plugins)")]
struct Cli {
    /// Initial prompt (interactive) or the prompt to run (with -p)
    prompt: Vec<String>,
    /// Headless: run the prompt, print the final answer, exit
    #[arg(short, long)]
    print: bool,
    /// Output mode: text (default), json (event stream), rpc (stdin/stdout JSON lines)
    #[arg(long, value_parser = ["text", "json", "rpc"])]
    mode: Option<String>,
    /// Shorthand for --mode json
    #[arg(long)]
    json: bool,
    /// Bidirectional JSON-RPC 2.0 over stdin/stdout (same as --mode rpc; `mare rpc schema`)
    #[arg(long)]
    rpc: bool,
    /// Model, e.g. openai/gpt-6.1-terra
    #[arg(short, long, global = true)]
    model: Option<String>,
    /// Reasoning effort (off, minimal, low, medium, high, xhigh)
    #[arg(short, long, global = true, visible_alias = "thinking")]
    effort: Option<String>,
    /// Only enable these tools (comma separated), e.g. --tools read,bash
    #[arg(long, global = true, value_delimiter = ',')]
    tools: Option<Vec<String>>,
    /// Append text to the system prompt
    #[arg(long, global = true, value_name = "TEXT")]
    append_system_prompt: Option<String>,
    /// Continue the most recent session in this directory
    #[arg(short = 'c', long = "continue")]
    continue_: bool,
    /// Resume a session (file path or id prefix); without a value opens the picker
    #[arg(short, long, num_args = 0..=1, default_missing_value = "")]
    resume: Option<String>,
    /// Do not persist this session
    #[arg(long)]
    no_session: bool,
    /// Stop after this many model turns in one prompt (headless exit code 4)
    #[arg(long, value_name = "N")]
    max_turns: Option<u32>,
    /// Stop the run after this long, e.g. 90s, 5m, 1h (headless exit code 4)
    #[arg(long, value_name = "DURATION")]
    timeout: Option<String>,
    /// Permission preset for this session: read-only | auto | full-access (SPEC §5.9)
    #[arg(long, value_parser = ["read-only", "auto", "full-access"])]
    permission: Option<String>,
    /// Shorthand for --permission full-access
    #[arg(long, conflicts_with = "permission")]
    yolo: bool,
    /// Headless / --rpc: also serve RPC on this session's peer socket and register it
    /// (interactive sessions always do unless `peer = false`; SPEC §5.11)
    #[arg(long)]
    peer: bool,
    /// Override config values: --set plugins.tools.edit_mode=replace
    #[arg(long = "set", value_name = "KEY=VALUE", global = true)]
    set: Vec<String>,
    /// Skip packages, user and project plugins (builtins only)
    #[arg(long, global = true)]
    no_plugins: bool,
    /// Trust this project for this run (load its plugins, skills, prompts, system prompt);
    /// overrides the saved decision, saves nothing (pi `--approve`)
    #[arg(long, global = true, conflicts_with = "no_approve")]
    approve: bool,
    /// Don't trust this project for this run, whatever was saved (pi `--no-approve`)
    #[arg(long, global = true)]
    no_approve: bool,
    /// Like `nvim --clean`: no user/project config, no user plugins, no packages, no state.json
    #[arg(long, global = true)]
    clean: bool,
    /// Write startup timing to a file (like Neovim's --startuptime)
    #[arg(long, value_name = "FILE", global = true)]
    startuptime: Option<PathBuf>,
    /// Start the TUI, quit once it is ready, and print how long each startup stage took
    /// (jcode startup_profile.rs)
    #[arg(long, global = true)]
    profile_startup: bool,
    /// Working directory
    #[arg(short = 'C', long, global = true)]
    cwd: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Package manager
    Pkg {
        #[command(subcommand)]
        action: PkgCmd,
    },
    /// Run as an Agent Client Protocol server over stdio
    Acp,
    /// Trust (or revoke trust for) the current project
    Trust {
        #[arg(long)]
        revoke: bool,
    },
    /// Print the runtime directory (read-only copies of builtin plugins and types)
    Runtime,
    /// Create a default ~/.config/mare/init.lua and .luarc.json
    Init,
    /// Check config, credentials, connectivity and plugins
    Doctor {
        /// Safe fixes only: create missing directories, tighten permissions (0700 / 0600)
        #[arg(long)]
        fix: bool,
    },
    /// sudo askpass helper (run by sudo through SUDO_ASKPASS while the TUI is open)
    #[command(hide = true)]
    Askpass { prompt: Option<String> },
    /// Talk to mare sessions over their peer sockets (SPEC §5.11)
    Peer {
        #[command(subcommand)]
        action: PeerCmd,
    },
    /// RPC protocol helpers
    Rpc {
        #[command(subcommand)]
        action: RpcCmd,
    },
    /// Windows enhanced sandbox: install, remove or inspect (SPEC §2.2, §5.9)
    Sandbox {
        #[command(subcommand)]
        action: SandboxCmd,
    },
}

#[derive(Subcommand, Debug)]
enum SandboxCmd {
    /// Install the enhanced tier (elevates once): sandbox accounts, deny-read ACLs, WFP filters
    Setup {
        /// Undo everything setup installed
        #[arg(long)]
        remove: bool,
        /// Extra path that sandboxed commands must not read (repeatable; also `sandbox.deny_read`)
        #[arg(long = "deny-read", value_name = "PATH")]
        deny_read: Vec<std::path::PathBuf>,
        /// Don't apply the built-in deny-read list (credentials, browser profiles)
        #[arg(long)]
        no_default_deny_read: bool,
    },
    /// Show the installed setup and run the self-test
    Status {
        /// Exit non-zero unless the enhanced tier passes its self-test (for CI)
        #[arg(long)]
        require_full: bool,
    },
}

#[derive(Subcommand, Debug)]
enum PeerCmd {
    /// Send a message to a session: by default the one this process runs under
    /// ($MARE_PEER_SOCKET, set for tools and hooks); held until its user confirms
    Send {
        /// a session's socket path or registered name (default: $MARE_PEER_SOCKET)
        #[arg(long)]
        to: Option<String>,
        /// the message (read from stdin when omitted)
        text: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
enum RpcCmd {
    /// Print the JSON Schema of the RPC protocol
    Schema,
}

#[derive(Subcommand, Debug)]
enum PkgCmd {
    /// Install packages declared in init.lua (respects mare-lock.json)
    Sync,
    /// Update packages to their latest revision and rewrite mare.lock
    Upgrade { name: Option<String> },
    /// Check every package out at the commit recorded in mare-lock.json (the lock is unchanged)
    Restore,
    /// List declared packages
    List,
    /// Remove checkouts no longer declared
    Clean,
}

/// `MARE_LOG` sets the level / filter (`info` by default; e.g. `debug`, `mare_binding=trace`).
fn init_logging() {
    // opened on the first log line, not at startup
    let writer = std::sync::Mutex::new(mare_shared::logfile::Lazy::new(
        &mare_shared::paths::log_dir(),
        mare_shared::logfile::MAX_BYTES,
        mare_shared::logfile::KEEP,
    ));
    let filter = tracing_subscriber::EnvFilter::try_from_env("MARE_LOG").unwrap_or_else(|_| "info".into());
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_ansi(false).with_writer(writer).try_init();
}

/// Prepare a crash report on panic (version, platform, panic, backtrace, recent events), redacted.
/// It's only written when the panic actually ends mare ([`write_crash_report`], called by
/// [`CrashGuard`] / the TUI's TermGuard): a panic mlua turns into a Lua error is recovered and
/// leaves no report (SPEC §5.1 "日志和崩溃记录").
fn install_crash_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let bt = std::backtrace::Backtrace::force_capture();
        let events = mare_kernel::recent_events().join("\n");
        let report = mare_shared::redact::redact_str(&format!(
            "mare {} crash\nos: {} {}\n\n{info}\n\nrecent events:\n{events}\n\nbacktrace:\n{bt}\n",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
        tracing::error!("panic: {}", mare_shared::redact::redact_str(&info.to_string()));
        *PENDING_REPORT.lock().unwrap_or_else(|e| e.into_inner()) = Some(report);
        // never write to the terminal while the TUI owns it; if the panic ends mare, TermGuard
        // prints the report path after restoring the terminal
        if !TUI_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
            prev(info);
        }
    }));
}

/// The newest panic's report, not yet written (recovered panics never get written).
static PENDING_REPORT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Write the pending crash report to `<state>/crashes/<time>/report.txt` (once); returns its path.
pub(crate) fn write_crash_report() -> Option<std::path::PathBuf> {
    let mut last = LAST_PANIC_REPORT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(report) = PENDING_REPORT.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let stamp =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let dir = mare_shared::paths::state_dir().join("crashes").join(stamp.to_string());
        if std::fs::create_dir_all(&dir).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            }
            let path = dir.join("report.txt");
            if std::fs::write(&path, report).is_ok() {
                *last = Some(path);
            }
        }
    }
    last.clone()
}

/// Dropped while the main thread unwinds out of `main` (a fatal panic outside the TUI): writes
/// the crash report and says where it is.
struct CrashGuard;

impl Drop for CrashGuard {
    fn drop(&mut self) {
        if std::thread::panicking()
            && !TUI_ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
            && let Some(p) = write_crash_report()
        {
            eprintln!("mare: crashed; report saved to {}", p.display());
        }
    }
}

/// Set while the TUI owns the terminal (raw mode): the panic hook stays silent then.
pub(crate) static TUI_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The written crash report (the TUI prints it after restoring the terminal on a fatal panic).
pub(crate) static LAST_PANIC_REPORT: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

/// `@path` prompt arguments: text files are attached inline; anything else stays as written.
fn expand_attachments(args: &[String], cwd: &std::path::Path) -> String {
    let mut text = vec![];
    let mut files = vec![];
    for a in args {
        if let Some(p) = a.strip_prefix('@') {
            let path = cwd.join(p);
            let is_image = matches!(
                path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
                Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp")
            );
            if !is_image && let Ok(content) = std::fs::read_to_string(&path) {
                files.push(format!("<file path=\"{p}\">\n{content}\n</file>"));
                continue;
            }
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
    // `mare __sandbox-exec …`: the Windows sandbox runner (spawned in place of a confined
    // command, like sandbox-exec / bwrap) — no runtime, no config, just start and mirror the child
    if std::env::args().nth(1).as_deref() == Some(mare_binding::winsandbox::RUNNER_ARG) {
        let args: Vec<String> = std::env::args().skip(2).collect();
        std::process::exit(mare_binding::winsandbox::runner_main(&args));
    }
    // `mare __sandbox-selftest …`: the enhanced tier's self-test, run inside the sandbox
    if std::env::args().nth(1).as_deref() == Some(mare_binding::winsandbox_user::SELFTEST_ARG) {
        let args: Vec<String> = std::env::args().skip(2).collect();
        std::process::exit(mare_binding::winsandbox_user::selftest_main(&args));
    }
    // before any thread exists: no core dumps / debugger attach / LD_* or DYLD_* injection
    hardening::apply();
    mare_shared::profile::start();
    // sandbox capability probes (child processes) run while the rest of startup proceeds
    mare_binding::ossandbox::warm();
    let cli = Cli::parse();
    mare_shared::profile::mark("cli parsed");
    init_logging();
    mare_shared::profile::mark("logging");
    install_crash_hook();
    let _crash = CrashGuard;
    // Actor model: the main Lua VM is owned by this single-threaded runtime; everything that
    // touches Lua runs on its LocalSet. Blocking work goes to the blocking pool.
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    let code = local.block_on(&rt, run(cli))?;
    rt.shutdown_timeout(std::time::Duration::from_millis(200));
    std::process::exit(code);
}

async fn run(cli: Cli) -> Result<i32> {
    let cwd = match &cli.cwd {
        Some(c) => dunce::canonicalize(c)?,
        None => std::env::current_dir()?,
    };
    let apply_overrides = |cfg: &mut Config| {
        for s in &cli.set {
            if let Some((k, v)) = parse_override(s) {
                cfg.set_dotted(&k, v);
            }
        }
    };

    if let Some(cmd) = &cli.command {
        match cmd {
            Cmd::Pkg { action } => {
                let mut cfg = mare_plugin::config_load::load(&cwd, false).await?;
                apply_overrides(&mut cfg);
                match action {
                    PkgCmd::Sync => mare_pkg::sync(&cfg.value, &mut |l| println!("{l}"))?,
                    PkgCmd::Upgrade { name } => {
                        mare_pkg::upgrade(&cfg.value, name.as_deref(), &mut |l| println!("{l}"))?
                    }
                    PkgCmd::Restore => mare_pkg::restore(&cfg.value, &mut |l| println!("{l}"))?,
                    PkgCmd::List => mare_pkg::list(&cfg.value, &mut |l| println!("{l}"))?,
                    PkgCmd::Clean => mare_pkg::remove_unused(&cfg.value, &mut |l| println!("{l}"))?,
                }
                return Ok(0);
            }
            Cmd::Trust { revoke } => {
                mare_config::trust::set(&cwd, !revoke)?;
                println!("{} {}", if *revoke { "untrusted" } else { "trusted" }, cwd.display());
                return Ok(0);
            }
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
            Cmd::Doctor { fix } => {
                let trusted = mare_config::trust::decision(&cwd).unwrap_or(false);
                return crate::doctor::run(&cwd, trusted, *fix).await;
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
    mare_shared::profile::mark("before trust");
    let trust = mare_config::trust::resolve_with(&cwd, mode == Mode::Tui, cli_trust);
    mare_shared::profile::mark("trust resolved");
    let trusted = !no_plugins && trust.trusted;
    // headless / RPC never ask (SPEC §3.3 part four): untrusted, and say why
    if trust.source == mare_config::trust::Source::Undecided && !no_plugins {
        eprintln!(
            "mare: this folder has project resources (.mare/…, .agents/skills) that were not loaded: \
             it isn't trusted yet — pass --approve, or open mare here once and answer the trust question"
        );
    }
    // CLI overrides; the host runs init.lua itself and merges these on top
    let mut cfg = Config::default();
    apply_overrides(&mut cfg);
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

    let mut prompt = expand_attachments(&cli.prompt, &cwd);
    if matches!(mode, Mode::Print | Mode::Json) && !std::io::stdin().is_terminal() {
        // piped stdin is appended to the prompt
        let mut s = String::new();
        use std::io::Read;
        std::io::stdin().read_to_string(&mut s)?;
        if !s.trim().is_empty() {
            prompt = if prompt.is_empty() { s } else { format!("{prompt}\n\n{s}") };
        }
    }

    let args = serde_json::json!({
        "continue": cli.continue_,
        "resume": cli.resume,
        "no_session": cli.no_session,
        "permission": if cli.yolo { Some("full-access".to_string()) } else { cli.permission.clone() },
        "prompt": prompt,
        // "trusted" | "untrusted" | "undecided": context labels AGENTS.md of untrusted projects
        "trust": trust.state(),
        // the TUI asks with an overlay after its first frame (then loads them, if trusted)
        "trust_pending": !no_plugins && trust.source == mare_config::trust::Source::Pending,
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
            let timeout = match cli.timeout.as_deref().map(crate::headless::parse_duration).transpose() {
                Ok(t) => t,
                Err(e) => return Ok(crate::headless::usage_error(json, &format!("--timeout: {e}"))),
            };
            // a host that can't start (init.lua, configuration) is a usage error: exit code 2
            let host = match Host::new(opts).await {
                Ok(h) => h,
                Err(e) => return Ok(crate::headless::usage_error(json, &format!("{e:#}"))),
            };
            if cli.peer {
                start_peer(&host);
            }
            crate::headless::run(host, prompt, json, timeout).await
        }
        Mode::Rpc => {
            let host = Host::new(opts).await?;
            if cli.peer {
                start_peer(&host);
            }
            crate::rpc::run(host).await
        }
        Mode::Acp => crate::acp::run(opts).await,
        Mode::Child => unreachable!(),
    }
}

/// Serve the peer socket and register (SPEC §5.11); failures only warn — the session still runs.
pub(crate) fn start_peer(host: &std::sync::Arc<Host>) {
    if let Err(e) = crate::peer::start(host) {
        tracing::warn!("peer socket unavailable: {e}");
    }
}
