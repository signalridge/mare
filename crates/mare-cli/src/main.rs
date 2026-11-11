use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

mod acp;
mod app;
mod approvals;
/// In-process TUI driver for the e2e tests (not a public API).
#[doc(hidden)]
pub use app::testkit;
#[cfg(unix)]
#[cfg(unix)]
mod askpass;
mod doctor;
mod editor_cmd;
mod hardening;
mod headless;
mod login_cmd;
mod not_sent;
mod peer;
mod plain;
mod rpc;
mod sandbox_cmd;
mod select_update;
mod signals;
mod startup_error;
mod terminal;

use mare_config::Config;
use mare_host::{Host, HostOptions};
use mare_shared::ui::Mode;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(all(feature = "jemalloc", not(feature = "mimalloc")))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[derive(Parser, Debug)]
#[command(
    name = "mare",
    version,
    long_version = LONG_VERSION,
    about = "Terminal coding agent harness (Rust core, Lua plugins)"
)]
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
    #[arg(long, conflicts_with = "mode")]
    json: bool,
    /// With --json: also emit the streaming deltas (`agent/stream`, `agent/tool-update`);
    /// without it the stream is item level (starts, messages, tool calls, usage)
    #[arg(long)]
    stream_deltas: bool,
    /// Bidirectional JSON-RPC 2.0 over stdin/stdout (same as --mode rpc; `mare rpc schema`)
    #[arg(long, conflicts_with_all = ["print", "json", "mode"])]
    rpc: bool,
    /// Model, e.g. openai/gpt-6.1-terra
    #[arg(short, long, global = true)]
    model: Option<String>,
    /// Reasoning effort (off, minimal, low, medium, high, xhigh, max)
    #[arg(short, long, global = true, visible_alias = "thinking")]
    effort: Option<String>,
    /// Only enable these tools (comma separated), e.g. --tools read,bash
    #[arg(long, global = true, value_delimiter = ',')]
    tools: Option<Vec<String>>,
    /// Append text to the system prompt
    #[arg(long, global = true, value_name = "TEXT")]
    append_system_prompt: Option<String>,
    /// Continue the most recent session in this directory (with --all: in any directory)
    #[arg(short = 'c', long = "continue")]
    continue_: bool,
    /// Resume a session: its id (or an unambiguous prefix), its name, -N (the Nth most recent)
    /// or a file path; without a value opens the picker
    #[arg(short, long, num_args = 0..=1, default_missing_value = "", allow_negative_numbers = true)]
    resume: Option<String>,
    /// With -c / --resume: look at sessions of every directory, not just this one
    #[arg(long)]
    all: bool,
    /// With -c / --resume: continue in a copy (a new session), leaving the original as it was
    #[arg(long)]
    fork_session: bool,
    /// Use this id for the new session (8-64 letters, digits, - or _; e.g. a UUID)
    #[arg(long, value_name = "ID")]
    session_id: Option<String>,
    /// Name the session (also `mare session new --name …`)
    #[arg(long, value_name = "NAME", global = true)]
    name: Option<String>,
    /// Do not persist this session
    #[arg(long)]
    no_session: bool,
    /// Stop after this many model turns in one prompt (headless exit code 4)
    #[arg(long, value_name = "N")]
    max_turns: Option<u32>,
    /// Stop the run after this long, e.g. 90s, 5m, 1h (headless exit code 4)
    #[arg(long, value_name = "DURATION", value_parser = crate::headless::parse_duration, conflicts_with = "rpc")]
    timeout: Option<std::time::Duration>,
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
    #[arg(long = "set", value_name = "KEY=VALUE", global = true, value_parser = mare_config::parse_override)]
    set: Vec<(String, serde_json::Value)>,
    /// Refuse to start when the configuration has warnings (unknown options, type errors,
    /// unparseable MARE_* values) instead of printing them
    #[arg(long, global = true)]
    strict_config: bool,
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
    /// Approve the project's and $MARE_MCP_CONFIG's MCP servers (remembered by name and
    /// configuration hash) without asking — for headless runs (SPEC §5.2.1)
    #[arg(long, global = true)]
    approve_mcps: bool,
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
    /// Sessions: `mare session new` creates an empty session and prints its id (for scripts:
    /// `mare -p --resume <id> …`)
    Session {
        #[command(subcommand)]
        action: SessionCmd,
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
        /// Print the checks as one JSON document
        #[arg(long)]
        json: bool,
    },
    /// Log in to a provider (default openai: ChatGPT); `mare login status` lists every provider
    Login {
        /// provider name, or `status`
        provider: Option<String>,
        /// Read an API key from stdin: `printenv OPENAI_API_KEY | mare login openai --with-api-key`
        #[arg(long)]
        with_api_key: bool,
        /// ChatGPT: sign in with a device code (no browser here, e.g. over SSH)
        #[arg(long, conflicts_with = "with_api_key")]
        device_auth: bool,
    },
    /// Remove a provider's stored credentials (all of them; tokens are revoked first)
    Logout { provider: Option<String> },
    /// Model catalogue: `mare models refresh` re-reads every logged-in provider's model list
    Models {
        #[command(subcommand)]
        action: ModelsCmd,
    },
    /// Print a shell completion script: `mare completion zsh > ~/.zfunc/_mare`
    Completion {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// sudo askpass helper (run by sudo through SUDO_ASKPASS while the TUI is open)
    #[command(hide = true)]
    Askpass { prompt: Option<String> },
    /// MCP servers: list, list-tools, enable, disable, login (SPEC §5.2.1)
    Mcp {
        #[command(subcommand)]
        action: McpCmd,
    },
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
enum ModelsCmd {
    /// Fetch the model lists (and models.dev metadata) now
    Refresh,
}

#[derive(Subcommand, Debug)]
enum McpCmd {
    /// Connect to every enabled server and print its state, tools and errors (exit 1 on problems)
    List,
    /// Print a server's tools with their input schemas
    ListTools { server: String },
    /// Enable a server in this project (kept in the state directory, not the config file)
    Enable { server: String },
    /// Disable a server in this project
    Disable { server: String },
    /// Log in to an OAuth server in the browser
    Login { server: String },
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
enum SessionCmd {
    /// Create an empty session in this directory and print its id
    New,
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
    let writer = std::sync::Mutex::new(mare_shared::logfile::Redacting(mare_shared::logfile::Lazy::new(
        &mare_shared::paths::log_dir(),
        mare_shared::logfile::MAX_BYTES,
        mare_shared::logfile::KEEP,
    )));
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
    mare_shared::ui::install_hooks(mare_tui::hooks());
    mare_shared::profile::start();
    // sandbox capability probes (child processes) run while the rest of startup proceeds
    mare_binding::ossandbox::warm();
    let cli = parse_cli();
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
    // --timeout bounds a headless run only (clap already refuses it with --rpc)
    if cli.timeout.is_some() && !matches!(mode, Mode::Print | Mode::Json) {
        eprintln!("mare: --timeout only applies to headless runs (-p / --json)");
        return Ok(2);
    }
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
        "prompt": prompt,
        // "trusted" | "untrusted" | "undecided": context labels AGENTS.md of untrusted projects
        "trust": trust.state(),
        "approve_mcps": cli.approve_mcps,
        // the TUI asks with an overlay after its first frame (then loads them, if trusted)
        "trust_pending": !no_plugins && trust.source == mare_config::trust::Source::Pending,
        // what decided (Host::settle_trust: plugins and the init.lua default may still decide)
        "trust_source": trust_source(trust.source),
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
            crate::headless::run(host, prompt, json, cli.stream_deltas, timeout).await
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
        Mode::Acp => crate::acp::run(opts).await,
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
async fn settle_headless_trust(host: &std::sync::Arc<Host>) -> anyhow::Result<()> {
    if host.settle_trust().await? {
        eprintln!(
            "mare: this folder has project resources (.mare/…, .agents/skills) that were not loaded: \
             it isn't trusted yet — pass --approve, or open mare here once and answer the trust question"
        );
    }
    Ok(())
}

/// `mare --version`: version, commit, commit date, target (build.rs).
const LONG_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    "\ncommit: ",
    env!("MARE_GIT_COMMIT"),
    "\ndate: ",
    env!("MARE_GIT_DATE"),
    "\ntarget: ",
    env!("MARE_TARGET"),
);

/// Parse the command line. A usage error in `--json` mode still ends with one `settled` line
/// (exit code 2), so a script reading the event stream always gets the outcome.
fn parse_cli() -> Cli {
    match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            use clap::error::ErrorKind;
            let args: Vec<String> = std::env::args().collect();
            let json = args.iter().any(|a| a == "--json" || a == "--mode=json")
                || args.windows(2).any(|w| w[0] == "--mode" && w[1] == "json");
            if json && !matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) {
                let first = e.to_string();
                let msg = first.lines().next().unwrap_or("invalid arguments").trim_start_matches("error: ");
                std::process::exit(crate::headless::usage_error(true, msg));
            }
            e.exit()
        }
    }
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
fn report_config_warnings(host: &Host, strict: bool) -> std::result::Result<(), String> {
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
fn report_plugin_warnings(host: &Host) {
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

/// Serve the peer socket and register (SPEC §5.11); failures only warn — the session still runs.
pub(crate) fn start_peer(host: &std::sync::Arc<Host>) {
    if let Err(e) = crate::peer::start(host) {
        tracing::warn!("peer socket unavailable: {e}");
    }
}
