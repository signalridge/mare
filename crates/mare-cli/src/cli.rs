//! The command line: `Cli` and its subcommands (clap), the long version text and parsing
//! (a usage error in `--json` mode still ends with one `settled` line).

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "mare",
    version,
    long_version = LONG_VERSION,
    about = "Terminal coding agent harness (Rust core, Lua plugins)"
)]
pub(crate) struct Cli {
    /// Initial prompt (interactive) or the prompt to run (with -p)
    pub(crate) prompt: Vec<String>,
    /// Headless: run the prompt, print the final answer, exit
    #[arg(short, long)]
    pub(crate) print: bool,
    /// Output mode: text (default), json (event stream), rpc (stdin/stdout JSON lines)
    #[arg(long, value_parser = ["text", "json", "rpc"])]
    pub(crate) mode: Option<String>,
    /// Shorthand for --mode json
    #[arg(long, conflicts_with = "mode")]
    pub(crate) json: bool,
    /// With --json: also emit the streaming deltas (`agent/stream`, `agent/tool-update`);
    /// without it the stream is item level (starts, messages, tool calls, usage)
    #[arg(long)]
    pub(crate) stream_deltas: bool,
    /// Bidirectional JSON-RPC 2.0 over stdin/stdout (same as --mode rpc; `mare rpc schema`)
    #[arg(long, conflicts_with_all = ["print", "json", "mode"])]
    pub(crate) rpc: bool,
    /// Model, e.g. openai/gpt-6.1-terra
    #[arg(short, long, global = true)]
    pub(crate) model: Option<String>,
    /// Reasoning effort (off, minimal, low, medium, high, xhigh, max)
    #[arg(short, long, global = true, visible_alias = "thinking")]
    pub(crate) effort: Option<String>,
    /// Only enable these tools (comma separated), e.g. --tools read,bash
    #[arg(long, global = true, value_delimiter = ',')]
    pub(crate) tools: Option<Vec<String>>,
    /// Append text to the system prompt
    #[arg(long, global = true, value_name = "TEXT")]
    pub(crate) append_system_prompt: Option<String>,
    /// Continue the most recent session in this directory (with --all: in any directory)
    #[arg(short = 'c', long = "continue")]
    pub(crate) continue_: bool,
    /// Resume a session: its id (or an unambiguous prefix), its name, -N (the Nth most recent)
    /// or a file path; without a value opens the picker
    #[arg(short, long, num_args = 0..=1, default_missing_value = "", allow_negative_numbers = true)]
    pub(crate) resume: Option<String>,
    /// With -c / --resume: look at sessions of every directory, not just this one
    #[arg(long)]
    pub(crate) all: bool,
    /// With -c / --resume: continue in a copy (a new session), leaving the original as it was
    #[arg(long)]
    pub(crate) fork_session: bool,
    /// Use this id for the new session (8-64 letters, digits, - or _; e.g. a UUID)
    #[arg(long, value_name = "ID")]
    pub(crate) session_id: Option<String>,
    /// Name the session (also `mare session new --name …`)
    #[arg(long, value_name = "NAME", global = true)]
    pub(crate) name: Option<String>,
    /// Do not persist this session
    #[arg(long)]
    pub(crate) no_session: bool,
    /// Stop after this many model turns in one prompt (headless exit code 4)
    #[arg(long, value_name = "N")]
    pub(crate) max_turns: Option<u32>,
    /// Stop the run after this long, e.g. 90s, 5m, 1h (headless exit code 4)
    #[arg(long, value_name = "DURATION", value_parser = crate::headless::parse_duration, conflicts_with = "rpc")]
    pub(crate) timeout: Option<std::time::Duration>,
    /// Permission preset for this session: read-only | auto | full-access (SPEC §5.9)
    #[arg(long, value_parser = ["read-only", "auto", "full-access"])]
    pub(crate) permission: Option<String>,
    /// Independent approval policy; never rejects requests without prompting
    #[arg(long, value_parser = ["ask", "never", "untrusted"])]
    pub(crate) approval_policy: Option<String>,
    /// Shorthand for --permission full-access
    #[arg(long, conflicts_with = "permission")]
    pub(crate) yolo: bool,
    /// Headless / --rpc: also serve RPC on this session's peer socket and register it
    /// (interactive sessions always do unless `peer = false`; SPEC §5.11)
    #[arg(long)]
    pub(crate) peer: bool,
    /// Override config values: --set plugins.tools.edit_mode=replace
    #[arg(long = "set", value_name = "KEY=VALUE", global = true, value_parser = mare_config::parse_override)]
    pub(crate) set: Vec<(String, serde_json::Value)>,
    /// Refuse to start when the configuration has warnings (unknown options, type errors,
    /// unparseable MARE_* values) instead of printing them
    #[arg(long, global = true)]
    pub(crate) strict_config: bool,
    /// Skip packages, user and project plugins (builtins only)
    #[arg(long, global = true)]
    pub(crate) no_plugins: bool,
    /// Trust this project for this run (load its plugins, skills, prompts, system prompt);
    /// overrides the saved decision, saves nothing (pi `--approve`)
    #[arg(long, global = true, conflicts_with = "no_approve")]
    pub(crate) approve: bool,
    /// Don't trust this project for this run, whatever was saved (pi `--no-approve`)
    #[arg(long, global = true)]
    pub(crate) no_approve: bool,
    /// Approve the project's and $MARE_MCP_CONFIG's MCP servers (remembered by name and
    /// configuration hash) without asking — for headless runs (SPEC §5.2.1)
    #[arg(long, global = true)]
    pub(crate) approve_mcps: bool,
    /// Like `nvim --clean`: no user/project config, no user plugins, no packages, no state.json
    #[arg(long, global = true)]
    pub(crate) clean: bool,
    /// Write startup timing to a file (like Neovim's --startuptime)
    #[arg(long, value_name = "FILE", global = true)]
    pub(crate) startuptime: Option<PathBuf>,
    /// Start the TUI, quit once it is ready, and print how long each startup stage took
    /// (jcode startup_profile.rs)
    #[arg(long, global = true)]
    pub(crate) profile_startup: bool,
    /// Working directory
    #[arg(short = 'C', long, global = true)]
    pub(crate) cwd: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) command: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
pub(crate) enum Cmd {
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
pub(crate) enum SandboxCmd {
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
        /// Exit non-zero unless all sandbox isolation capabilities are fully enforced
        #[arg(long)]
        require_full: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum ModelsCmd {
    /// Fetch the model lists (and models.dev metadata) now
    Refresh,
}

#[derive(Subcommand, Debug)]
pub(crate) enum McpCmd {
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
pub(crate) enum PeerCmd {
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
pub(crate) enum SessionCmd {
    /// Create an empty session in this directory and print its id
    New,
}

#[derive(Subcommand, Debug)]
pub(crate) enum RpcCmd {
    /// Print the JSON Schema of the RPC protocol
    Schema,
}

#[derive(Subcommand, Debug)]
pub(crate) enum PkgCmd {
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
pub(crate) fn parse_cli() -> Cli {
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
                mare_binding::platform::exit(crate::headless::usage_error(true, msg));
            }
            e.exit()
        }
    }
}
