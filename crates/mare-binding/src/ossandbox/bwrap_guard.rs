//! Bubblewrap mount points for absent protected `.mare` directories.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use super::Policy;

/// Keep a shared lock on each mount point. Only its creator may remove the same empty inode,
/// and only after every other cooperating sandbox has released its shared lock.
pub(super) struct SyntheticMount {
    path: PathBuf,
    file: Option<File>,
    created: bool,
    dev: u64,
    ino: u64,
}

impl SyntheticMount {
    pub fn synthetic_path(&self) -> Option<&Path> {
        self.created.then_some(self.path.as_path())
    }
}

fn remove_if_owned(path: &Path, dev: u64, ino: u64) {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return };
    if meta.file_type().is_dir() && meta.dev() == dev && meta.ino() == ino {
        let _ = std::fs::remove_dir(path); // never recursively delete another process's data
    }
}

impl Drop for SyntheticMount {
    fn drop(&mut self) {
        let Some(file) = self.file.take() else { return };
        if !self.created {
            return;
        }
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            remove_if_owned(&self.path, self.dev, self.ino);
            return;
        }
        // Never block the UI waiting for another sandbox. The kernel releases flock on crash;
        // if this process exits first, an empty mount point may remain but user data is untouched.
        let path = self.path.clone();
        let (dev, ino) = (self.dev, self.ino);
        let _ = std::thread::Builder::new().name("mare-mount-cleanup".into()).spawn(move || {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                remove_if_owned(&path, dev, ino);
            }
        });
    }
}

/// Install an empty directory without replacing a path another process created concurrently.
fn install(path: &Path) -> Result<Option<(u64, u64)>, String> {
    let parent = path.parent().ok_or_else(|| "sandbox: protected path has no parent".to_string())?;
    let tmp = tempfile::Builder::new()
        .prefix(".mare-mask-")
        .tempdir_in(parent)
        .map_err(|e| format!("sandbox: cannot prepare protected mount under {}: {e}", parent.display()))?;
    let meta = std::fs::symlink_metadata(tmp.path()).map_err(|e| e.to_string())?;
    let source = CString::new(tmp.path().as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    let target = CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    let result = unsafe {
        libc::renameat2(libc::AT_FDCWD, source.as_ptr(), libc::AT_FDCWD, target.as_ptr(), libc::RENAME_NOREPLACE)
    };
    if result != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::AlreadyExists {
            return Ok(None);
        }
        return Err(format!("sandbox: cannot install protected mount point {}: {err}", path.display()));
    }
    // Prevent the old temporary-name destructor from touching a concurrently reused name.
    let _ = tmp.keep();
    Ok(Some((meta.dev(), meta.ino())))
}

fn hold(path: &Path) -> Result<SyntheticMount, String> {
    for _ in 0..8 {
        let created = match std::fs::symlink_metadata(path) {
            Ok(_) => None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => install(path)?,
            Err(e) => return Err(format!("sandbox: cannot inspect protected path {}: {e}", path.display())),
        };
        let file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("sandbox: cannot open protected path {}: {e}", path.display())),
        };
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
            return Err(format!(
                "sandbox: cannot lock protected path {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        let fd_meta = file.metadata().map_err(|e| e.to_string())?;
        let Ok(path_meta) = std::fs::symlink_metadata(path) else { continue };
        if path_meta.file_type().is_symlink() || (fd_meta.dev(), fd_meta.ino()) != (path_meta.dev(), path_meta.ino()) {
            continue;
        }
        let owned = created.is_some_and(|id| id == (fd_meta.dev(), fd_meta.ino()));
        return Ok(SyntheticMount {
            path: path.to_path_buf(),
            file: Some(file),
            created: owned,
            dev: fd_meta.dev(),
            ino: fd_meta.ino(),
        });
    }
    Err(format!("sandbox: protected path {} kept changing", path.display()))
}

pub(super) fn prepare(policy: &Policy) -> Result<Vec<SyntheticMount>, String> {
    let mut mounts = Vec::new();
    let grants = policy.granted_in_protected();
    for path in policy.protected_subpaths() {
        if path.file_name().is_none_or(|name| name != ".mare") || grants.iter().any(|g| path.starts_with(g)) {
            continue;
        }
        // An explicit PARTIAL acceptance may permit a symlink; don't follow it here.
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            continue;
        }
        mounts.push(hold(&path)?);
    }
    Ok(mounts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ossandbox::level::Level;
    use mlua::Value;

    fn policy(root: &Path) -> Policy {
        Policy::build(Level::WorkspaceWrite, root, None, &Value::Boolean(true)).unwrap()
    }

    #[test]
    fn overlapping_sandboxes_keep_the_shared_mount_until_the_last_user_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let p = policy(dir.path());
        let first = prepare(&p).unwrap();
        let second = prepare(&p).unwrap();
        assert!(dir.path().join(".mare").is_dir());
        drop(first);
        assert!(dir.path().join(".mare").is_dir(), "another sandbox still holds the mount");
        drop(second);
        for _ in 0..100 {
            if !dir.path().join(".mare").exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the last sandbox did not release the synthetic mount");
    }

    #[test]
    fn overlapping_processes_keep_the_mount_until_both_finish() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Command, Stdio};
        if let Some(root) = std::env::var_os("MARE_TEST_MOUNT_CHILD") {
            let root = PathBuf::from(root);
            let guard = prepare(&policy(&root)).unwrap();
            println!("MARE_MOUNT_CHILD_READY");
            std::io::stdout().flush().unwrap();
            for _ in 0..500 {
                if root.join("release-child").exists() {
                    drop(guard);
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("parent never released mount holder");
        }
        let dir = tempfile::tempdir().unwrap();
        let first = prepare(&policy(dir.path())).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ossandbox::bwrap_guard::tests::overlapping_processes_keep_the_mount_until_both_finish",
                "--nocapture",
            ])
            .env("MARE_TEST_MOUNT_CHILD", dir.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut sent = false;
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if !sent && line.contains("MARE_MOUNT_CHILD_READY") {
                    let _ = tx.send(());
                    sent = true;
                }
            }
        });
        if rx.recv_timeout(std::time::Duration::from_secs(5)).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child did not acquire the mount");
        }
        drop(first);
        assert!(dir.path().join(".mare").is_dir(), "a second process still holds the mount");
        std::fs::write(dir.path().join("release-child"), "release").unwrap();
        assert!(child.wait().unwrap().success());
        for _ in 0..100 {
            if !dir.path().join(".mare").exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the mount remained after the second process exited");
    }

    #[test]
    fn cleanup_never_deletes_new_data_or_a_replacement_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mare");
        let guard = prepare(&policy(dir.path())).unwrap();
        std::fs::write(path.join("user-data"), "keep").unwrap();
        drop(guard);
        assert_eq!(std::fs::read_to_string(path.join("user-data")).unwrap(), "keep");
        std::fs::remove_dir_all(&path).unwrap();
        let guard = prepare(&policy(dir.path())).unwrap();
        std::fs::rename(&path, dir.path().join("old-mount")).unwrap();
        std::fs::create_dir(&path).unwrap();
        drop(guard);
        assert!(path.is_dir(), "a different inode belongs to somebody else");
    }
}
