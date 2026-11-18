//! Filesystem-only discovery of Git worktree markers.

use std::io::Read;
use std::path::{Path, PathBuf};

/// Return a worktree's validated Git directory, without consulting Git environment overrides.
pub fn git_dir(root: &Path) -> Option<PathBuf> {
    git_dir_checked(root, |_| true)
}

/// Like [`git_dir`], but check every path before accessing it (for sandboxed callers).
pub fn git_dir_checked(root: &Path, mut can_read: impl FnMut(&Path) -> bool) -> Option<PathBuf> {
    fn read(path: &Path, limit: u64) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        std::fs::File::open(path).ok()?.take(limit + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() as u64 <= limit).then_some(bytes)
    }

    fn path(bytes: &[u8]) -> Option<PathBuf> {
        if bytes.contains(&0) {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
        }
        #[cfg(not(unix))]
        {
            Some(PathBuf::from(std::str::from_utf8(bytes).ok()?))
        }
    }

    fn trim_newlines(mut bytes: &[u8]) -> &[u8] {
        while bytes.last().is_some_and(|c| *c == b'\n' || *c == b'\r') {
            bytes = &bytes[..bytes.len() - 1];
        }
        bytes
    }

    let marker = root.join(".git");
    if !can_read(&marker) {
        return None;
    }
    let meta = std::fs::metadata(&marker).ok()?;
    let gitdir = if meta.is_dir() {
        marker
    } else if meta.is_file() && meta.len() <= 1 << 20 {
        let bytes = read(&marker, 1 << 20)?;
        let name = trim_newlines(bytes.strip_prefix(b"gitdir: ")?);
        if name.is_empty() {
            return None;
        }
        root.join(path(name)?)
    } else {
        return None;
    };

    // Git setup.c validates HEAD in the worktree-specific directory, then objects and refs in
    // its common directory (which may be named by a worktree's relative `commondir` file).
    let head = gitdir.join("HEAD");
    if !can_read(&head) {
        return None;
    }
    let head_meta = std::fs::symlink_metadata(&head).ok()?;
    let valid_head = if head_meta.file_type().is_symlink() {
        std::fs::read_link(&head).ok()?.to_string_lossy().starts_with("refs/")
    } else if head_meta.is_file() {
        let mut content = Vec::new();
        std::fs::File::open(&head).ok()?.take(255).read_to_end(&mut content).ok()?;
        let symbolic = content.strip_prefix(b"ref:").is_some_and(|s| {
            let s = s.iter().position(|c| !c.is_ascii_whitespace()).map_or(&s[s.len()..], |i| &s[i..]);
            s.starts_with(b"refs/")
        });
        symbolic || content.len() >= 40 && content[..40].iter().all(u8::is_ascii_hexdigit)
    } else {
        false
    };
    if !valid_head {
        return None;
    }
    let common_file = gitdir.join("commondir");
    if !can_read(&common_file) {
        return None;
    }
    let common = if common_file.exists() {
        if !common_file.is_file() {
            return None;
        }
        let bytes = read(&common_file, 1 << 20)?;
        let name = trim_newlines(&bytes);
        if name.is_empty() {
            return None;
        }
        gitdir.join(path(name)?)
    } else {
        gitdir.clone()
    };
    let objects = common.join("objects");
    let refs = common.join("refs");
    (can_read(&objects) && objects.join(".").is_dir() && can_read(&refs) && refs.join(".").is_dir()).then_some(gitdir)
}

/// Return the nearest containing worktree, skipping invalid markers.
pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors().find(|dir| git_dir(dir).is_some()).map(Path::to_path_buf)
}
