//! Detachable sessions: an interactive session whose process does not belong to the terminal it
//! was started in, so closing that terminal (or losing the SSH connection) leaves it running.
//!
//! - The **worker** is the normal `mare` process with the host, Lua and the TUI. It leads its own
//!   session and runs on a pseudo-terminal it holds itself ([`serve`]).
//! - The **relay** connects a real terminal to a worker over `<state>/attach/<pid>.sock`
//!   ([`relay`], frames in [`frame`]). It knows nothing about the session.
//! - `mare` with `detachable` on starts a worker and becomes its relay ([`launch`]);
//!   `mare bg attach` is the same relay for a worker that is already running.
//!
//! A connection to the socket is as good as the session's keyboard. The directory is therefore
//! host-protected (`mare_binding::ossandbox::protected`), and a session is only detachable when
//! the sandbox can hide it from the commands it confines.

#[cfg(unix)]
mod cli;
#[cfg(unix)]
mod connection;
#[cfg(unix)]
mod frame;
#[cfg(unix)]
mod launch;
#[cfg(unix)]
mod relay;
#[cfg(unix)]
mod serve;

use std::sync::Mutex;

use mare_shared::ui::Mode;

use crate::cli::{BgCmd, Cli, Cmd};

#[cfg(unix)]
pub(crate) use serve::{
    detach, fail_background_startup, init_session, is_background, is_worker, mark_startup_ready, name, observe_host,
    set_name, watch,
};

/// Set by the launcher for the worker, which removes it: the terminal size to start with.
const WORKER_ENV: &str = "MARE_DETACH_WORKER";
/// The worker's pid, for the processes it starts: attaching to the session one runs in would feed
/// the session its own output.
#[cfg(unix)]
const SELF_ENV: &str = "MARE_DETACHED_PID";
const OPTION: &str = "detachable";
const OPTION_ENV: &str = "MARE_DETACHABLE";

/// What happened to the terminal behind a worker.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) enum TerminalEvent {
    /// another terminal took the place of the last one
    Attached,
    Detached,
}

/// Why this session is not detachable although it was asked for, for the TUI to show.
static NOTICE: Mutex<Option<String>> = Mutex::new(None);

pub(crate) fn take_notice() -> Option<String> {
    NOTICE.lock().unwrap_or_else(|e| e.into_inner()).take()
}

#[cfg(unix)]
fn socket_path(pid: u32) -> std::path::PathBuf {
    mare_shared::paths::attach_dir().join(format!("{pid}.sock"))
}

#[cfg(unix)]
fn bg_out_path(pid: u32) -> std::path::PathBuf {
    serve::bg_out_path_in(&mare_shared::paths::log_dir(), pid)
}

/// Quote `arg` for a POSIX shell when it is empty or contains anything outside plain safe
/// characters.
#[cfg(any(unix, test))]
pub(super) fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b':' | b'@' | b'-'))
    {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// The exact `mare bg attach …` command for `label`, safe to run in a POSIX shell. Adds `--` when
/// `label` starts with `-` so clap does not treat it as an option.
#[cfg(any(unix, test))]
pub(super) fn attach_command(label: &str) -> String {
    let quoted = shell_quote(label);
    if label.starts_with('-') { format!("mare bg attach -- {quoted}") } else { format!("mare bg attach {quoted}") }
}

/// In a worker, take the terminal and wait for the relay that started it; `false` in every other
/// process. Must run before any other thread exists.
pub(crate) fn start_worker() -> bool {
    let Some(spec) = std::env::var_os(WORKER_ENV) else { return false };
    #[cfg(unix)]
    {
        let started = match spec.to_str().and_then(launch::WorkerSpec::parse) {
            Some(spec) => serve::start(&spec),
            None => Err(anyhow::anyhow!("{WORKER_ENV} is internal to mare and cannot be set by hand")),
        };
        if let Err(e) = started {
            eprintln!("mare: cannot start a detachable session: {e:#}");
            mare_binding::platform::exit(1);
        }
        true
    }
    #[cfg(not(unix))]
    {
        let _ = spec;
        false
    }
}

/// The `detachable` option: it is needed before `init.lua` runs, so only `--set` and the
/// environment count.
fn wanted(cli: &Cli) -> bool {
    match cli.set.iter().rev().find(|(name, _)| name == OPTION) {
        Some((_, value)) => value.as_bool() == Some(true),
        None => std::env::var(OPTION_ENV).is_ok_and(|v| mare_shared::env::parse_env_truthy(&v)),
    }
}

/// `mare bg …`, `mare --bg …`, and an interactive session with `detachable` on: run it as a
/// relay (or launch and exit for `--bg`) and return the exit code. `None`: go on with this
/// process as usual.
pub(crate) fn launch(cli: &Cli) -> Option<i32> {
    if let Some(Cmd::Bg { action }) = &cli.command {
        return Some(bg(action.as_ref()));
    }
    if cli.bg {
        return Some(launch_bg(cli));
    }
    if is_worker()
        || cli.command.is_some()
        || !wanted(cli)
        || crate::resolve_mode(cli) != Mode::Tui
        || crate::plain::is_dumb(&|k| std::env::var(k).ok())
    {
        return None;
    }
    let reason = match start() {
        Ok(code) => return Some(code),
        Err(reason) => reason,
    };
    let notice = format!("This session is not detachable: {reason}");
    *NOTICE.lock().unwrap_or_else(|e| e.into_inner()) = Some(notice);
    None
}

#[cfg(unix)]
fn start() -> Result<i32, String> {
    mare_binding::ossandbox::protected::producer_gate(false)?;
    launch::run().map_err(|e| e.to_string())
}

#[cfg(unix)]
fn launch_bg(cli: &Cli) -> i32 {
    if cli.command.is_some() {
        eprintln!("mare: --bg cannot be used with a subcommand");
        return 2;
    }
    if cli.resume.as_deref() == Some("") {
        eprintln!("mare: --bg cannot open the session picker; pass a session to --resume or use -c");
        return 2;
    }
    let cwd = match &cli.cwd {
        Some(c) => match dunce::canonicalize(c) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("mare: cannot access directory {}: {e}", c.display());
                return 2;
            }
        },
        None => match std::env::current_dir() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("mare: cannot determine current working directory: {e} (use --cwd to specify one)");
                return 2;
            }
        },
    };
    if !cli.clean {
        let cli_trust = if cli.trust {
            Some(true)
        } else if cli.no_trust {
            Some(false)
        } else {
            None
        };
        let mut cfg = mare_config::Config::default();
        crate::commands::apply_set_overrides(&mut cfg, &cli.set);
        let trust_default = match mare_config::trust::DefaultTrust::before_config(&cfg.value) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("mare: {e}");
                return 2;
            }
        };
        let trust = mare_config::trust::resolve_with_default(&cwd, true, cli_trust, trust_default);
        if trust.source == mare_config::trust::Source::Pending {
            eprintln!(
                "mare: trust for {} is undecided; decide with `mare trust`, run `mare` there once, or pass --trust or --no-trust",
                cwd.display()
            );
            return 2;
        }
    }
    if let Err(reason) = mare_binding::ossandbox::protected::producer_gate(false) {
        eprintln!("mare: cannot start a background session: {reason}");
        return 1;
    }
    let has_prompt = cli.prompt.iter().any(|s| !s.is_empty());
    match launch::run_bg(has_prompt) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("mare: cannot start a background session: {e}");
            1
        }
    }
}

#[cfg(unix)]
fn bg(action: Option<&BgCmd>) -> i32 {
    match action {
        None => cli::list(false),
        Some(BgCmd::Attach { target }) => cli::attach(target.as_deref()),
        Some(BgCmd::List { json }) => cli::list(*json),
        Some(BgCmd::Stop { target }) => cli::stop(target),
    }
}

/// Report an error that ends the process. A worker says it on the session's terminal before the
/// relay lets go of it; any other process leaves it to `main`.
pub(crate) fn fail(error: &anyhow::Error) {
    if is_worker() {
        eprintln!("Error: {error:?}");
        finish(1);
        mare_binding::platform::exit(1);
    }
}

/// The process exits with `code`: the relay gets the last output and the code.
pub(crate) fn finish(code: i32) {
    #[cfg(unix)]
    serve::finish(code, std::time::Duration::from_secs(2));
    #[cfg(not(unix))]
    let _ = code;
}

/// [`finish`] for a forced exit, which can't wait for a slow terminal.
pub(crate) fn force_finish(code: i32) {
    #[cfg(unix)]
    serve::finish(code, std::time::Duration::from_millis(200));
    #[cfg(not(unix))]
    let _ = code;
}

#[cfg(not(unix))]
mod unsupported {
    use super::{BgCmd, Cli, TerminalEvent};

    const REASON: &str = "detachable sessions are not available on Windows yet";

    pub(super) fn start() -> Result<i32, String> {
        Err(REASON.into())
    }

    pub(super) fn launch_bg(_: &Cli) -> i32 {
        eprintln!("mare: {REASON}");
        2
    }

    pub(super) fn bg(_: Option<&BgCmd>) -> i32 {
        eprintln!("mare: {REASON}");
        2
    }

    pub(crate) fn is_worker() -> bool {
        false
    }

    pub(crate) fn is_background() -> bool {
        false
    }

    pub(crate) fn mark_startup_ready() {}

    pub(crate) fn fail_background_startup(_: &str) -> bool {
        false
    }

    pub(crate) fn init_session(_: &std::path::Path, _: Option<&str>) -> Option<String> {
        None
    }

    pub(crate) fn name() -> Option<String> {
        None
    }

    pub(crate) fn set_name(_: &str) {}

    pub(crate) fn observe_host(_: &std::sync::Arc<mare_host::Host>) {}

    pub(crate) fn watch(_: impl Fn(TerminalEvent) + Send + 'static) {}

    pub(crate) fn detach() {}
}
#[cfg(not(unix))]
use unsupported::{bg, launch_bg, start};
#[cfg(not(unix))]
pub(crate) use unsupported::{
    detach, fail_background_startup, init_session, is_background, is_worker, mark_startup_ready, name, observe_host,
    set_name, watch,
};

#[cfg(test)]
mod tests {
    use super::{attach_command, shell_quote};

    #[test]
    fn attach_command_quotes_special_and_dash_names_for_posix_sh() {
        assert_eq!(shell_quote("demo-1a2b"), "demo-1a2b");
        assert_eq!(attach_command("demo-1a2b"), "mare bg attach demo-1a2b");
        assert_eq!(attach_command("my proj"), "mare bg attach 'my proj'");
        assert_eq!(attach_command("it's a proj"), "mare bg attach 'it'\\''s a proj'");
        assert_eq!(attach_command("-flag"), "mare bg attach -- -flag");
        assert_eq!(attach_command("-my 'proj'"), "mare bg attach -- '-my '\\''proj'\\'''");
        assert_eq!(attach_command(""), "mare bg attach ''");
    }
}
