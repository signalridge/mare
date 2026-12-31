//! Stable `SSH_AUTH_SOCK` symlink for detachable workers (Kimi pattern).
//!
//! A detachable worker starts with `SSH_AUTH_SOCK=<state>/agent/<pid>.sock` inside a private
//! `0700` directory owned by this user. The symlink exists only when the active client has an SSH
//! agent: each attach atomically retargets it (temp symlink + `rename(2)`), an attach without an
//! agent removes it, and worker exit removes it. A stale symlink left by a killed worker with the
//! same pid is removed at startup and never stops the new worker.

use std::io;
use std::path::{Path, PathBuf};

/// Maximum accepted byte length for an `SSH_AUTH_SOCK` target path.
const MAX_TARGET_LEN: usize = 4096;
/// Maximum symlink hops followed when checking whether a target points back at our own link.
const MAX_SELF_CHECK_HOPS: usize = 8;

/// Whether `target` is a plausible, control-character-free absolute socket path.
pub(super) fn is_valid_target(target: &str) -> bool {
    !target.is_empty()
        && target.len() <= MAX_TARGET_LEN
        && !target.chars().any(char::is_control)
        && Path::new(target).is_absolute()
}

/// Whether `target` names `link_path` itself (directly or through a short symlink chain).
fn is_self_target(target: &Path, link_path: &Path) -> bool {
    let link_lex = mare_shared::paths::lexical(link_path);
    if mare_shared::paths::lexical(target) == link_lex {
        return true;
    }
    let mut cur = target.to_path_buf();
    for _ in 0..MAX_SELF_CHECK_HOPS {
        let Ok(next) = std::fs::read_link(&cur) else { break };
        let resolved = if next.is_absolute() { next } else { cur.parent().map_or(next.clone(), |p| p.join(next)) };
        if mare_shared::paths::lexical(&resolved) == link_lex {
            return true;
        }
        cur = resolved;
    }
    false
}

/// Manages one worker's `<dir>/<pid>.sock` symlink.
#[derive(Debug)]
pub(super) struct AgentLink {
    dir: PathBuf,
    path: PathBuf,
    pid: u32,
    seq: u64,
}

impl AgentLink {
    /// Prepare `<dir>` (`0700`, owned by this user, not a symlink) and remove any stale symlink
    /// left behind by a killed worker with the same `pid`.
    pub(super) fn open(dir: PathBuf, pid: u32) -> io::Result<Self> {
        mare_binding::peers::ensure_private_dir(&dir)?;
        let path = dir.join(format!("{pid}.sock"));
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let _ = std::fs::remove_file(&path);
            }
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} already exists and is not a symlink", path.display()),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(Self { dir, path, pid, seq: 0 })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Atomically point the symlink at `target` (`Ok(true)`), ignore an invalid or self-referential
    /// target (`Ok(false)`), or remove the symlink when `target` is `None`.
    pub(super) fn sync(&mut self, target: Option<&str>) -> io::Result<bool> {
        let Some(target) = target else {
            self.remove();
            return Ok(true);
        };
        if !is_valid_target(target) {
            return Ok(false);
        }
        let target_path = Path::new(target);
        if is_self_target(target_path, &self.path) {
            return Ok(false);
        }
        mare_binding::peers::ensure_private_dir(&self.dir)?;
        self.seq = self.seq.wrapping_add(1);
        let temp = self.dir.join(format!(".{}.{}.tmp", self.pid, self.seq));
        let _ = std::fs::remove_file(&temp);
        std::os::unix::fs::symlink(target_path, &temp)?;
        if let Err(e) = std::fs::rename(&temp, &self.path) {
            let _ = std::fs::remove_file(&temp);
            return Err(e);
        }
        Ok(true)
    }

    /// Remove the symlink if it is still a symlink.
    pub(super) fn remove(&self) {
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.file_type().is_symlink()) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Drop for AgentLink {
    fn drop(&mut self) {
        self.remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn agent_link_lifecycle_checks_mode_retargets_atomically_and_rejects_self_or_bad_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("agent");
        let pid = 4242;

        // Simulate a stale symlink left by a killed worker with the same pid.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let stale_link = dir.join(format!("{pid}.sock"));
        std::os::unix::fs::symlink("/tmp/dead-agent.sock", &stale_link).unwrap();

        let mut link = AgentLink::open(dir.clone(), pid).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(std::fs::symlink_metadata(link.path()).is_err(), "stale symlink removed on open");

        // Rejects invalid targets and never creates a link.
        for bad in ["", "relative/agent.sock", "/tmp/bad\n.sock", "/tmp/bad\0.sock"] {
            assert_eq!(link.sync(Some(bad)).unwrap(), false, "{bad:?}");
            assert!(std::fs::symlink_metadata(link.path()).is_err());
        }
        let too_long = format!("/{}", "a".repeat(MAX_TARGET_LEN));
        assert_eq!(link.sync(Some(&too_long)).unwrap(), false);

        // Self-target and indirect symlink loop are refused.
        let own = link.path().to_string_lossy().into_owned();
        assert_eq!(link.sync(Some(&own)).unwrap(), false);
        let bounce = tmp.path().join("bounce.sock");
        std::os::unix::fs::symlink(link.path(), &bounce).unwrap();
        assert_eq!(link.sync(Some(&bounce.to_string_lossy())).unwrap(), false);

        // First agent creates the symlink.
        assert_eq!(link.sync(Some("/tmp/ssh-1/agent.1")).unwrap(), true);
        assert_eq!(std::fs::read_link(link.path()).unwrap(), Path::new("/tmp/ssh-1/agent.1"));

        // Second agent atomically replaces it.
        assert_eq!(link.sync(Some("/tmp/ssh-2/agent.2")).unwrap(), true);
        assert_eq!(std::fs::read_link(link.path()).unwrap(), Path::new("/tmp/ssh-2/agent.2"));

        // Self-target leaves the previous valid target intact (never points at itself).
        assert_eq!(link.sync(Some(&own)).unwrap(), false);
        assert_eq!(std::fs::read_link(link.path()).unwrap(), Path::new("/tmp/ssh-2/agent.2"));

        // Attach without an agent removes the symlink.
        assert_eq!(link.sync(None).unwrap(), true);
        assert!(std::fs::symlink_metadata(link.path()).is_err());

        // Drop removes a live symlink.
        assert_eq!(link.sync(Some("/tmp/ssh-3/agent.3")).unwrap(), true);
        let path = link.path().to_path_buf();
        drop(link);
        assert!(std::fs::symlink_metadata(&path).is_err());
    }

    #[test]
    fn agent_link_refuses_symlinked_directory_and_non_symlink_file() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let sym_dir = tmp.path().join("sym-agent");
        std::os::unix::fs::symlink(&real, &sym_dir).unwrap();
        assert!(AgentLink::open(sym_dir, 100).is_err());

        let dir = tmp.path().join("agent");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let regular = dir.join("100.sock");
        std::fs::write(&regular, b"not a symlink").unwrap();
        assert_eq!(AgentLink::open(dir, 100).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    }
}
