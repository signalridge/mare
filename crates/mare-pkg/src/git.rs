//! Running git (SPEC §3.3 part one): never waits for terminal input (lazy.nvim
//! `manage/process.lua` `Process:env`: `GIT_TERMINAL_PROMPT=0`, `ssh -oBatchMode=yes`, no
//! inherited `GIT_DIR` / `GIT_WORK_TREE` / `GIT_INDEX_FILE`), carries the transport allowlist,
//! and is killed with its process group on timeout (lazy.nvim `git.timeout`) or cancellation.

use std::cell::RefCell;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio_util::sync::CancellationToken;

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

/// lazy.nvim `git.timeout` (seconds).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

thread_local! {
    static CANCEL: RefCell<Option<CancellationToken>> = const { RefCell::new(None) };
}

/// Run `f` (any `mare_pkg` operation, on this thread) so that cancelling `token` kills the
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

/// `GIT_SSH_COMMAND` with batch mode: the user's own command gets `-oBatchMode=yes` appended.
pub fn ssh_command(user: Option<&str>) -> String {
    match user.map(str::trim).filter(|s| !s.is_empty()) {
        Some(u) if u.contains("BatchMode") => u.to_string(),
        Some(u) => format!("{u} -oBatchMode=yes"),
        None => "ssh -oBatchMode=yes".into(),
    }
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

fn kill_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // the child leads its own process group (process_group(0)): ssh / remote helpers die too
        if let Ok(pid) = i32::try_from(child.id()) {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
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
    if cancelled() {
        bail!("cancelled");
    }
    let mut c = Command::new("git");
    if let Some(d) = dir {
        c.current_dir(d);
    }
    c.args(crate::source::protocol_flags(allow_insecure))
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", ssh_command(std::env::var("GIT_SSH_COMMAND").ok().as_deref()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for v in REPO_ENV {
        c.env_remove(v);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // its own group: killable as a tree, and never the terminal's foreground group
        c.process_group(0);
    }
    let mut child = c.spawn().context("running git")?;
    let out = reader(child.stdout.take().expect("piped"));
    let err = reader(child.stderr.take().expect("piped"));
    let start = Instant::now();
    let stopped = loop {
        if let Some(st) = child.try_wait().context("waiting for git")? {
            break Ok(st);
        }
        if cancelled() {
            break Err("cancelled".to_string());
        }
        if start.elapsed() >= timeout {
            break Err(format!(
                "timed out after {}s (mare.o.pkg.timeout) and was stopped",
                timeout.as_secs_f64().round().max(1.0)
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let what = args.iter().find(|a| !a.starts_with('-')).copied().unwrap_or("git");
    let status = match stopped {
        Ok(st) => st,
        Err(why) => {
            kill_tree(&mut child);
            let _ = child.wait();
            bail!("git {what} {why}");
        }
    };
    // a grandchild that outlived git may still hold the pipes: don't wait on it forever
    let grace = Duration::from_secs(2);
    let stdout = out.recv_timeout(grace).unwrap_or_default();
    let stderr = err.recv_timeout(grace).unwrap_or_default();
    if !status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&stderr).trim());
    }
    Ok(String::from_utf8_lossy(&stdout).trim().to_string())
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

    #[test]
    fn a_cancelled_token_stops_before_git_starts() {
        let t = CancellationToken::new();
        t.cancel();
        let e = with_cancel(&t, || run(None, &["--version"], DEFAULT_TIMEOUT, false)).unwrap_err();
        assert!(e.to_string().contains("cancelled"));
        assert!(!cancelled(), "the token is scoped to with_cancel");
    }
}
