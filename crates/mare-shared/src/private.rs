//! Files and directories private to the current user (SPEC §3.3.1, §5.11): credentials, session
//! files, locks, the peer registry, state.
//!
//! - Unix: directories 0700, files 0600, from creation (whatever the umask);
//! - Windows (no mode bits): a protected DACL granting full control to the current user, SYSTEM
//!   and Administrators only, set by the creating call itself (`SECURITY_ATTRIBUTES`), so the
//!   object never exists with the inherited ACL, even empty — after Codex
//!   `windows-sandbox-rs/src/bin/setup_main/win/sandbox_users.rs:493` (its protected setup
//!   marker). A private directory's ACEs are inheritable: what is created inside it is private
//!   too. Without this, files took the parent's ACL — private under the user profile, but open to
//!   every local user under e.g. a `MARE_HOME` in `C:\mare` (`C:\` grants Users read).
//!
//! Existing objects keep their permissions (as with Unix `mode` at creation); `mare doctor --fix`
//! tightens them.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

#[cfg(windows)]
#[path = "private_win.rs"]
mod win;
#[cfg(windows)]
pub use win::{check, check_handle, check_owner_handle, restrict, testing, user_sid};

/// Create `dir` and any missing parents; a directory created here is private (Unix: every
/// created component 0700; Windows: the leaf, whose inheritable DACL covers its contents).
pub fn create_dir_all(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
    }
    #[cfg(windows)]
    {
        win::create_dir_all(dir)
    }
}

/// Create one private directory exclusively. The parent must already exist.
pub fn create_dir_new(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(dir)
    }
    #[cfg(windows)]
    {
        win::create_dir_new(dir)
    }
}

/// Create `path` exclusively (fails if it exists), private from creation, open for writing.
pub fn create_new(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(path)
    }
    #[cfg(windows)]
    {
        win::create_new(path)
    }
}

/// Open `path` with `o` (which must allow creating it); a file created by this call is private.
pub fn open(o: &mut OpenOptions, path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600).open(path)
    }
    #[cfg(windows)]
    {
        // `OpenOptions` can't carry a security descriptor: create the missing file private
        // first (losing that race to another creator is fine), then open it as asked
        match create_new(path) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        o.open(path)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn exclusive_private_directory_rejects_existing_directory() {
        let root = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        super::testing::open_to_everyone(root.path());
        let dir = root.path().join("attachments");
        super::create_dir_new(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        }
        #[cfg(windows)]
        assert_eq!(super::check(&dir), Ok(()));
        std::fs::write(dir.join("keep"), "original").unwrap();
        assert_eq!(super::create_dir_new(&dir).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(dir.join("keep")).unwrap(), "original");
    }
}
