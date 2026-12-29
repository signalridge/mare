//! Running git: never waits for terminal input or a credential dialog
//! ([`NON_INTERACTIVE`]; lazy.nvim `manage/process.lua` `Process:env`: `GIT_TERMINAL_PROMPT=0`, `ssh -oBatchMode=yes`, no
//! inherited `GIT_DIR` / `GIT_WORK_TREE` / `GIT_INDEX_FILE`), carries the transport allowlist,
//! and is killed with its process group on timeout (lazy.nvim `git.timeout`) or cancellation.

use std::cell::RefCell;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
#[cfg(unix)]
use process_wrap::std::ProcessGroup;
use process_wrap::std::{ChildWrapper, CommandWrap};
#[cfg(windows)]
use process_wrap::std::{CreationFlags, JobObject};
use tokio_util::sync::CancellationToken;

/// Typed cancellation/timeout error for git and package lock operations.
#[derive(Debug)]
pub(crate) enum AbortError {
    Cancelled { what: Option<String> },
    TimedOut { what: String, secs: f64 },
}

impl std::fmt::Display for AbortError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled { what: Some(what) } => write!(f, "git {what} cancelled"),
            Self::Cancelled { what: None } => f.write_str("cancelled"),
            Self::TimedOut { what, secs } => {
                write!(f, "git {what} timed out after {secs}s (mare.o.plugins.timeout) and was stopped")
            }
        }
    }
}

impl std::error::Error for AbortError {}

/// Variables that point git at a particular repository (`git rev-parse --local-env-vars`, minus
/// the user's `GIT_CONFIG*`): a git hook exports them, and a mare started from one would
/// otherwise run every package command against that repository (lazy.nvim clears `GIT_DIR`,
/// `GIT_WORK_TREE`, `GIT_INDEX_FILE`).
const REPO_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
];

/// The environment that keeps git from asking anyone anything.
/// - `GIT_TERMINAL_PROMPT=0`: no prompt on the terminal.
/// - `GIT_ASKPASS=` (empty): git's prompt asks `GIT_ASKPASS`, then `core.askPass`, then
///   `SSH_ASKPASS` before the terminal (git `prompt.c` `git_prompt`); an empty `GIT_ASKPASS` is
///   "set" and so skips the other two. Git Bash exports `SSH_ASKPASS=git-askpass.exe`
///   (`/etc/profile.d/env.sh`) and Linux desktops a GUI askpass: without this git opens a
///   dialog and waits for it until the timeout.
/// - `GCM_INTERACTIVE=never`: Git Credential Manager (the credential helper Git for Windows
///   installs) answers from what it has stored, or fails, instead of opening a sign-in window.
///   Other credential helpers still run, so stored credentials keep working.
const NON_INTERACTIVE: &[(&str, &str)] =
    &[("GIT_TERMINAL_PROMPT", "0"), ("GIT_ASKPASS", ""), ("GCM_INTERACTIVE", "never")];

/// lazy.nvim `git.timeout` (seconds).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

thread_local! {
    static CANCEL: RefCell<Option<CancellationToken>> = const { RefCell::new(None) };
}

/// Run `f` (any `mare_plugin_manager` operation, on this thread) so that cancelling `token` kills the
/// running git and makes the operation stop with an error.
pub fn with_cancel<R>(token: &CancellationToken, f: impl FnOnce() -> R) -> R {
    let prev = CANCEL.with(|c| c.replace(Some(token.clone())));
    struct Restore(Option<CancellationToken>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let prev = self.0.take();
            CANCEL.with(|c| *c.borrow_mut() = prev);
        }
    }
    let _restore = Restore(prev);
    f()
}

/// The token of the operation running on this thread, so worker threads it starts can carry it.
pub(crate) fn current_token() -> Option<CancellationToken> {
    CANCEL.with(|c| c.borrow().clone())
}

/// The operation running on this thread was cancelled.
pub fn cancelled() -> bool {
    CANCEL.with(|c| c.borrow().as_ref().is_some_and(|t| t.is_cancelled()))
}

/// `GIT_SSH_COMMAND` with batch mode: the user's own command gets `-oBatchMode=yes` appended
/// (`-batch` when it runs plink, which git drives as its `plink` variant and which has no `-o`).
pub fn ssh_command(user: Option<&str>) -> String {
    match user.map(str::trim).filter(|s| !s.is_empty()) {
        Some(u) if u.contains("BatchMode") => u.to_string(),
        Some(u) if is_plink(u) => {
            if u.split_whitespace().any(|w| w == "-batch") {
                u.to_string()
            } else {
                format!("{u} -batch")
            }
        }
        Some(u) => format!("{u} -oBatchMode=yes"),
        None => "ssh -oBatchMode=yes".into(),
    }
}

/// Whether an ssh command runs plink (its first word, quotes allowed; see [`is_plink_prog`]).
fn is_plink(cmd: &str) -> bool {
    let cmd = cmd.trim();
    let prog = match cmd.strip_prefix(['"', '\'']) {
        Some(rest) => rest.split(['"', '\'']).next().unwrap_or(rest),
        None => cmd.split_whitespace().next().unwrap_or(cmd),
    };
    is_plink_prog(prog)
}

/// Whether a program path is plink (git's variant detection: the base name, `.exe` stripped,
/// case-insensitive). TortoisePlink is git's own `tortoiseplink` variant (git already passes it
/// `-batch`), so it isn't matched.
fn is_plink_prog(prog: &str) -> bool {
    let base = prog.trim().rsplit(['/', '\\']).next().unwrap_or(prog).to_ascii_lowercase();
    base.strip_suffix(".exe").unwrap_or(&base) == "plink"
}

/// Commands that may talk to a remote (and so may start ssh): only these look up the user's
/// `core.sshCommand`, the rest keep their single git process.
const REMOTE_COMMANDS: &[&str] = &["clone", "fetch", "ls-remote", "pull", "push", "remote", "submodule"];

/// A variable as the git child sees it: the explicit `env` (even empty) wins over mare's own.
fn git_var(env: &[(&str, &str)], key: &str) -> Option<String> {
    env.iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.to_string())
        .or_else(|| std::env::var(key).ok())
        .filter(|s| !s.trim().is_empty())
}

#[cfg(windows)]
const NULL_DEVICE: &str = "NUL";
#[cfg(not(windows))]
const NULL_DEVICE: &str = "/dev/null";

fn git_safety_flags() -> [&'static str; 6] {
    ["-c", "safe.bareRepository=explicit", "-c", const_hooks_path_flag(), "-c", "core.fsmonitor=false"]
}

const fn const_hooks_path_flag() -> &'static str {
    if cfg!(windows) { "core.hooksPath=NUL" } else { "core.hooksPath=/dev/null" }
}

/// The `core.sshCommand` configured in global or system git config (never local repo config).
fn configured_ssh_command(env: &[(&str, &str)]) -> Option<String> {
    let empty_dir = tempfile::tempdir().ok();
    let cwd = empty_dir.as_ref().map(|d| d.path().to_path_buf()).unwrap_or_else(std::env::temp_dir);
    for scope in ["--global", "--system"] {
        let mut c = Command::new("git");
        c.current_dir(&cwd)
            .args(["-c", "safe.bareRepository=explicit", "config", scope, "--get", "core.sshCommand"])
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        for v in REPO_ENV {
            c.env_remove(v);
        }
        if let Some(val) = c
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
        {
            return Some(val);
        }
    }
    let _ = NULL_DEVICE;
    None
}

/// The `GIT_SSH_COMMAND` a git command runs with, following git's own
/// precedence `GIT_SSH_COMMAND` > `core.sshCommand` > `GIT_SSH`. A plain `ssh -oBatchMode=yes`
/// would silently replace the user's configured command (lazy.nvim does that); instead the
/// user's own command gets batch mode appended: their `GIT_SSH_COMMAND` if set, else the
/// `core.sshCommand` git would use in `dir`. `None` — leave `GIT_SSH_COMMAND` unset — when only
/// `GIT_SSH` is set (plink on Windows, say): it takes no arguments, and setting
/// `GIT_SSH_COMMAND` would override it (`mare doctor` hints at `-batch`, [`ssh_doctor`]).
fn ssh_env(args: &[&str], env: &[(&str, &str)]) -> Option<String> {
    if let Some(user) = git_var(env, "GIT_SSH_COMMAND") {
        return Some(ssh_command(Some(&user)));
    }
    let remote = args.iter().find(|a| !a.starts_with('-')).is_some_and(|a| REMOTE_COMMANDS.contains(a));
    if remote && let Some(configured) = configured_ssh_command(env) {
        return Some(ssh_command(Some(&configured)));
    }
    if git_var(env, "GIT_SSH").is_some() {
        return None;
    }
    Some(ssh_command(None))
}

/// `mare doctor`: only `GIT_SSH` names the ssh program and it is plink,
/// which mare leaves alone — without `-batch` a host-key or password prompt waits for input
/// nobody gives until the git timeout.
pub fn ssh_doctor() -> Option<(String, bool, String)> {
    ssh_doctor_with(&[])
}

fn ssh_doctor_with(env: &[(&str, &str)]) -> Option<(String, bool, String)> {
    if git_var(env, "GIT_SSH_COMMAND").is_some() {
        return None;
    }
    let prog = git_var(env, "GIT_SSH")?;
    if !is_plink_prog(&prog) || configured_ssh_command(env).is_some() {
        return None;
    }
    let quoted = if prog.contains(' ') { format!("\"{prog}\"") } else { prog.clone() };
    Some((
        "git ssh".into(),
        false,
        format!(
            "GIT_SSH={prog} (plink) runs without -batch, so a host-key or password prompt stalls package \
             installs until the git timeout; set GIT_SSH_COMMAND='{quoted} -batch' (or core.sshCommand) instead"
        ),
    ))
}

/// Words in git's / ssh's stderr that mean the server wanted credentials we won't prompt for.
pub fn is_auth_failure(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    [
        "terminal prompts disabled",
        "could not read username",
        "could not read password",
        "authentication failed",
        "permission denied (publickey",
        "host key verification failed",
        "requested url returned error: 401",
        "requested url returned error: 403",
    ]
    .iter()
    .any(|k| m.contains(k))
}

/// Spawn a prepared command contained as a tree via `process-wrap`: its own process group on
/// Unix (`ProcessGroup::leader`), a suspended-until-adopted Job Object (`CreationFlags` +
/// `JobObject`, without `KILL_ON_JOB_CLOSE`) on Windows. On normal exit background descendants
/// (e.g. `git gc --auto`) may continue; on timeout or cancellation `start_kill` ends the tree.
fn spawn_contained(c: Command) -> Result<Box<dyn ChildWrapper>> {
    let mut wrap = CommandWrap::from(c);
    #[cfg(unix)]
    wrap.wrap(ProcessGroup::leader());
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        wrap.wrap(CreationFlags(CREATE_NO_WINDOW.0));
        wrap.wrap(JobObject);
    }
    wrap.spawn().context("running git")
}

/// Bounded wait for git process-group grandchildren to exit after SIGKILL.
#[cfg(unix)]
const GROUP_REAP_TIMEOUT: Duration = Duration::from_secs(1);
/// Poll interval while waiting for git process-group grandchildren to exit.
#[cfg(unix)]
const GROUP_REAP_POLL: Duration = Duration::from_millis(10);
/// Poll interval while waiting for a running git child process.
const CHILD_WAIT_POLL: Duration = Duration::from_millis(20);
/// Drain grace for stdout/stderr reader threads after git exits.
const PIPE_DRAIN_GRACE: Duration = Duration::from_secs(2);

fn poll_pause(interval: Duration) {
    std::thread::sleep(interval);
}

/// Wait briefly for any grandchildren in `git`'s process group (e.g. `git-remote-https`,
/// `git-fetch-pack`) to finish exiting after SIGKILL so nothing still touches the checkout dir.
#[cfg(unix)]
fn wait_group_gone(pid: u32) {
    if let Ok(pgid) = i32::try_from(pid) {
        let deadline = Instant::now() + GROUP_REAP_TIMEOUT;
        while Instant::now() < deadline {
            // SAFETY: signal 0 only checks whether any process remains in the process group.
            let rc = unsafe { libc::kill(-pgid, 0) };
            if rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                break;
            }
            poll_pause(GROUP_REAP_POLL);
        }
    }
}

fn reader(mut r: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = vec![];
        let _ = r.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    rx
}

/// Run git with the allowlist and the non-interactive environment; stdout (trimmed) on success.
pub fn run(dir: Option<&Path>, args: &[&str], timeout: Duration, allow_insecure: bool) -> Result<String> {
    run_with(dir, args, timeout, allow_insecure, &[])
}

fn run_contained(c: Command, what: &str, timeout: Duration) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    let mut child = spawn_contained(c)?;
    let pid = child.id();
    let out = reader(child.stdout().take().expect("piped"));
    let err = reader(child.stderr().take().expect("piped"));
    let start = Instant::now();
    let stopped = loop {
        // Poll only the direct child so a normal exit never waits for or fails on lingering
        // background descendants (e.g. `git gc --auto`).
        if let Some(st) = child.inner_mut().try_wait().context("waiting for git")? {
            break Ok(st);
        }
        if cancelled() {
            break Err(AbortError::Cancelled { what: Some(what.to_string()) });
        }
        if start.elapsed() >= timeout {
            break Err(AbortError::TimedOut { what: what.to_string(), secs: timeout.as_secs_f64().round().max(1.0) });
        }
        poll_pause(CHILD_WAIT_POLL);
    };
    let status = match stopped {
        Ok(st) => st,
        Err(why) => {
            let _ = child.start_kill();
            #[cfg(unix)]
            {
                let _ = child.inner_mut().wait();
                wait_group_gone(pid);
            }
            #[cfg(windows)]
            if child.wait().is_err() {
                let _ = child.inner_mut().wait();
            }
            #[cfg(not(unix))]
            let _ = pid;
            return Err(why.into());
        }
    };
    // a grandchild that outlived git may still hold the pipes: don't wait on it forever
    let stdout = out.recv_timeout(PIPE_DRAIN_GRACE).unwrap_or_default();
    let stderr = err.recv_timeout(PIPE_DRAIN_GRACE).unwrap_or_default();
    Ok((status, stdout, stderr))
}

/// [`run`] with extra environment variables for git (tests: a private git config).
fn run_with(
    dir: Option<&Path>,
    args: &[&str],
    timeout: Duration,
    allow_insecure: bool,
    env: &[(&str, &str)],
) -> Result<String> {
    if cancelled() {
        return Err(AbortError::Cancelled { what: None }.into());
    }
    let mut c = Command::new("git");
    let empty_dir = if dir.is_none() { tempfile::tempdir().ok() } else { None };
    if let Some(d) = dir {
        c.current_dir(d);
    } else if let Some(empty) = &empty_dir {
        c.current_dir(empty.path());
    }
    c.args(crate::source::protocol_flags(allow_insecure)).args(git_safety_flags());
    #[cfg(windows)]
    c.args(["-c", "core.longpaths=true"]);
    c.args(args)
        .envs(NON_INTERACTIVE.iter().copied())
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match ssh_env(args, env) {
        Some(ssh) => c.env("GIT_SSH_COMMAND", ssh),
        // only GIT_SSH: an empty GIT_SSH_COMMAND would still shadow it in git
        None => c.env_remove("GIT_SSH_COMMAND"),
    };
    for v in REPO_ENV {
        c.env_remove(v);
    }
    let what = args.iter().find(|a| !a.starts_with('-')).copied().unwrap_or("git");
    let (status, stdout, stderr) = run_contained(c, what, timeout)?;
    if !status.success() {
        let cmd = mare_shared::redact::redact_str(&args.join(" "));
        let err = mare_shared::redact::redact_str(String::from_utf8_lossy(&stderr).trim());
        bail!("git {cmd} failed: {err}");
    }
    Ok(String::from_utf8_lossy(&stdout).trim().to_string())
}

/// Isolated `git` `Command` for unit tests in `dir`, with inherited `GIT_*` variables cleared
/// so an active hook or worktree (`GIT_DIR` / `GIT_WORK_TREE`) cannot redirect writes into the
/// developer repository.
#[cfg(test)]
pub(crate) fn test_git(dir: &Path) -> Command {
    let mut c = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            c.env_remove(key);
        }
    }
    c.current_dir(dir);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_batch_mode_is_appended_to_the_users_command() {
        assert_eq!(ssh_command(None), "ssh -oBatchMode=yes");
        assert_eq!(ssh_command(Some("ssh -i ~/.ssh/work")), "ssh -i ~/.ssh/work -oBatchMode=yes");
        assert_eq!(ssh_command(Some("ssh -oBatchMode=yes")), "ssh -oBatchMode=yes");
    }

    /// A fake ssh set as `core.sshCommand` in a private global git config: git runs it (mare's
    /// default didn't replace it) with `-oBatchMode=yes` appended; a `GIT_SSH_COMMAND` the user
    /// set wins over the config, as in git, and gets the same treatment.
    #[cfg(unix)]
    #[test]
    fn the_users_core_ssh_command_is_kept_with_batch_mode_appended() {
        use std::os::unix::fs::PermissionsExt;
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let fake = |name: &str| {
            let script = d.path().join(name);
            let log = d.path().join(format!("{name}.log"));
            std::fs::write(&script, format!("#!/bin/sh\necho \"$@\" >> '{}'\nexit 255\n", log.display())).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            (script.to_string_lossy().into_owned(), log)
        };
        let (cfg_ssh, cfg_log) = fake("cfg-ssh");
        let (env_ssh, env_log) = fake("env-ssh");
        let global = d.path().join("gitconfig");
        std::fs::write(&global, format!("[core]\n\tsshCommand = {cfg_ssh}\n")).unwrap();
        let home = d.path().to_string_lossy().into_owned();
        let global = global.to_string_lossy().into_owned();
        let base = [
            ("HOME", home.as_str()),
            ("GIT_CONFIG_GLOBAL", global.as_str()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_SSH", ""),
        ];
        let url = "ssh://git@mare-test.invalid/repo.git";
        let ls = |env: &[(&str, &str)]| run_with(None, &["ls-remote", url], DEFAULT_TIMEOUT, false, env);

        assert!(ls(&[&base[..], &[("GIT_SSH_COMMAND", "")]].concat()).is_err());
        let called = std::fs::read_to_string(&cfg_log).expect("core.sshCommand was not used");
        assert!(called.contains("-oBatchMode=yes") && called.contains("mare-test.invalid"), "{called}");
        let cfg_calls = called.lines().count();

        assert!(ls(&[&base[..], &[("GIT_SSH_COMMAND", env_ssh.as_str())]].concat()).is_err());
        let called = std::fs::read_to_string(&env_log).expect("GIT_SSH_COMMAND was not used");
        assert!(called.contains("-oBatchMode=yes"), "{called}");
        let after = std::fs::read_to_string(&cfg_log).unwrap().lines().count();
        assert_eq!(after, cfg_calls, "the env var wins over the config");
    }

    #[test]
    fn plink_gets_batch_not_an_openssh_option() {
        assert_eq!(ssh_command(Some("plink -i key.ppk")), "plink -i key.ppk -batch");
        assert_eq!(ssh_command(Some(r#""C:\Program Files\PuTTY\PLINK.EXE" -v"#)).rsplit(' ').next(), Some("-batch"));
        assert_eq!(ssh_command(Some("plink -batch")), "plink -batch");
        assert!(is_plink_prog(r"C:\Program Files\PuTTY\plink.exe"));
        assert!(!is_plink_prog("/usr/bin/ssh") && !is_plink_prog("TortoisePlink.exe"));
    }

    /// git's precedence GIT_SSH_COMMAND > core.sshCommand > GIT_SSH: with
    /// only GIT_SSH set (plink), mare doesn't set GIT_SSH_COMMAND, git runs the user's program as
    /// is, and `mare doctor` hints at `-batch`.
    #[cfg(unix)]
    #[test]
    fn only_git_ssh_is_left_alone_and_doctor_hints_batch() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let global = d.path().join("gitconfig");
        std::fs::write(&global, "").unwrap();
        // a fake plink: records its arguments, then fails like an unreachable host
        let bin = d.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let plink = bin.join("plink");
        let log = d.path().join("plink.log");
        std::fs::write(&plink, format!("#!/bin/sh\necho \"$@\" >> '{}'\nexit 255\n", log.display())).unwrap();
        std::fs::set_permissions(&plink, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (home, global, plink) = (
            d.path().to_string_lossy().into_owned(),
            global.to_string_lossy().into_owned(),
            plink.to_string_lossy().into_owned(),
        );
        let base = [
            ("HOME", home.as_str()),
            ("GIT_CONFIG_GLOBAL", global.as_str()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_SSH_COMMAND", ""),
        ];
        let with_plink = [&base[..], &[("GIT_SSH", plink.as_str())]].concat();
        let url = "ssh://git@mare-test.invalid/repo.git";
        assert_eq!(ssh_env(&["ls-remote", url], &with_plink), None, "GIT_SSH alone is not overridden");
        assert_eq!(ssh_env(&["status"], &with_plink), None);
        let without = [&base[..], &[("GIT_SSH", "")]].concat();
        assert_eq!(ssh_env(&["ls-remote", url], &without).as_deref(), Some("ssh -oBatchMode=yes"));
        let both = [&with_plink[..], &[("GIT_SSH_COMMAND", "ssh -i k")]].concat();
        let both: Vec<_> = both.iter().filter(|(k, v)| !(*k == "GIT_SSH_COMMAND" && v.is_empty())).copied().collect();
        assert_eq!(ssh_env(&["ls-remote", url], &both).as_deref(), Some("ssh -i k -oBatchMode=yes"));

        let (name, ok, detail) = ssh_doctor_with(&with_plink).expect("a doctor hint for plink");
        assert_eq!(name, "git ssh");
        assert!(!ok && detail.contains("-batch") && detail.contains(&plink), "{detail}");
        assert!(ssh_doctor_with(&[&base[..], &[("GIT_SSH", "/usr/bin/ssh")]].concat()).is_none());
        assert!(ssh_doctor_with(&both).is_none(), "GIT_SSH_COMMAND wins over GIT_SSH");

        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        // git itself ran the plink program, without mare's OpenSSH option
        assert!(run_with(None, &["ls-remote", url], DEFAULT_TIMEOUT, false, &with_plink).is_err());
        let called = std::fs::read_to_string(&log).expect("GIT_SSH (plink) was not used");
        assert!(called.contains("mare-test.invalid") && !called.contains("BatchMode"), "{called}");
    }

    #[test]
    fn the_protocol_allowlist_blocks_remote_helpers_in_git_itself() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let marker = d.path().join("pwned");
        let url = format!("ext::sh -c touch% {}", marker.to_string_lossy());
        let e = run(None, &["ls-remote", &url], DEFAULT_TIMEOUT, true).unwrap_err().to_string();
        assert!(e.contains("not allowed") || e.contains("unsupported"), "{e}");
        assert!(!marker.exists());
    }

    /// The tree is in the job from its first instruction: a grandchild (`powershell` under `cmd`)
    /// exclusively locks a file, signals readiness on stdout, and sleeps 30s. Killing the
    /// `JobObject`-wrapped child must terminate the grandchild too (closing the pipe and releasing
    /// the exclusive file lock promptly; killing only the direct `cmd` child would leave it held).
    #[cfg(windows)]
    #[test]
    fn a_job_holds_the_whole_tree_and_ends_it() {
        use std::io::{BufRead, BufReader};

        let d = tempfile::tempdir().unwrap();
        let script = d.path().join("hold_lock.ps1");
        let lock_file = d.path().join("gc.lock");
        std::fs::write(
            &script,
            "$f = [System.IO.File]::Open($args[0], [System.IO.FileMode]::Create, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)\n\
             [Console]::Out.WriteLine('READY')\n\
             [Console]::Out.Flush()\n\
             Start-Sleep -Seconds 30\n\
             $f.Close()\n",
        )
        .unwrap();
        let mut c = Command::new("cmd");
        c.args(["/c", "powershell", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script)
            .arg(&lock_file)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = spawn_contained(c).expect("spawn");
        let stdout = child.stdout().take().expect("piped");
        let (ready_tx, ready_rx) = mpsc::channel();
        let (eof_tx, eof_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if line.trim() == "READY" {
                    let _ = ready_tx.send(());
                    break;
                }
                line.clear();
            }
            let mut sink = Vec::new();
            let _ = reader.read_to_end(&mut sink);
            let _ = eof_tx.send(());
        });

        // starting cmd and PowerShell can take over 10 s on a loaded machine; the kill limits below stay
        ready_rx.recv_timeout(Duration::from_secs(60)).expect("grandchild did not become ready");
        let pre_err = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_file)
            .expect_err("grandchild should hold exclusive lock while alive");
        assert_eq!(pre_err.raw_os_error(), Some(32), "expected ERROR_SHARING_VIOLATION, got {pre_err}");
        child.kill().expect("kill job");
        assert!(child.try_wait().expect("try_wait").is_some());
        eof_rx.recv_timeout(Duration::from_secs(5)).expect("grandchild kept pipe open after job kill");
        // TerminateJobObject initiates process teardown asynchronously; wait up to 5s (vs 30s
        // sleep if the grandchild survived) for the kernel to close its exclusive file handle.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match std::fs::OpenOptions::new().read(true).write(true).open(&lock_file) {
                Ok(_) => break,
                Err(err) if Instant::now() < deadline => {
                    let _ = err;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(err) => panic!("grandchild survived job termination and kept lock held: {err}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn normal_exit_does_not_wait_for_background_descendant() {
        let d = tempfile::tempdir().unwrap();
        let tmp_pid = d.path().join("bg.pid.tmp");
        let pid_file = d.path().join("bg.pid");
        let mut c = Command::new("sh");
        c.args([
            "-c",
            &format!(
                "sleep 2 </dev/null >/dev/null 2>&1 & echo $! > '{}' && mv '{}' '{}' && exit 0",
                tmp_pid.display(),
                tmp_pid.display(),
                pid_file.display()
            ),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let start = Instant::now();
        let (status, _, _) = run_contained(c, "sh", Duration::from_secs(5)).expect("normal exit");
        assert!(status.success());
        assert!(start.elapsed() < Duration::from_millis(1500), "waited on detached descendant");
        let bg_pid: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        let alive = unsafe { libc::kill(bg_pid, 0) };
        assert_eq!(alive, 0, "detached descendant {bg_pid} should still be running on normal exit");
        unsafe {
            libc::kill(bg_pid, libc::SIGKILL);
        }
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_kills_process_group_descendants() {
        let d = tempfile::tempdir().unwrap();
        let tmp_pid = d.path().join("bg.pid.tmp");
        let pid_file = d.path().join("bg.pid");
        let mut c = Command::new("sh");
        c.args([
            "-c",
            &format!(
                "sleep 30 </dev/null >/dev/null 2>&1 & echo $! > '{}' && mv '{}' '{}' && wait",
                tmp_pid.display(),
                tmp_pid.display(),
                pid_file.display()
            ),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let t = CancellationToken::new();
        let tc = t.clone();
        let pf = pid_file.clone();
        let killer = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !pf.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(pf.exists(), "background descendant never wrote ready pidfile");
            tc.cancel();
        });
        let err = with_cancel(&t, || run_contained(c, "sh", Duration::from_secs(10))).unwrap_err();
        killer.join().unwrap();
        assert!(err.to_string().contains("cancelled"), "{err}");
        let bg_pid: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        let rc = unsafe { libc::kill(bg_pid, 0) };
        assert_eq!(rc, -1, "descendant process {bg_pid} survived cancellation");
    }

    #[test]
    fn a_cancelled_token_stops_before_git_starts() {
        let t = CancellationToken::new();
        t.cancel();
        let e = with_cancel(&t, || run(None, &["--version"], DEFAULT_TIMEOUT, false)).unwrap_err();
        assert!(e.to_string().contains("cancelled"));
        assert!(!cancelled(), "the token is scoped to with_cancel");
    }
}
