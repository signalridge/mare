//! Physical path resolution as the kernel sees it (symlinks per component, `..` after them).

use std::path::{Component, Path, PathBuf};

pub fn expand(p: &str, cwd: &Path) -> PathBuf {
    let pb = mare_shared::paths::expand(p);
    if pb.is_absolute() { pb } else { cwd.join(pb) }
}

pub(crate) fn lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// The physical path the kernel would open for `p`: symlinks are resolved component by
/// component and `..` applies to the *resolved* parent, as the kernel does (so `ws/link/..` is
/// the parent of link's target, never `ws/`). Components that don't exist yet (a file about to
/// be created) are appended lexically — a missing directory can't be a link. Callers check the
/// returned path and then write to that same path (dsh fs-sandbox `index.ts:148-175`: return the
/// canonical target and act on it). One implementation for every backend (Windows included,
/// `dunce` strips `\\?\`).
pub fn resolve(p: &Path) -> PathBuf {
    mare_shared::paths::resolve_canonical_lexical(p)
}

/// Case-folding key for comparing paths on case-insensitive file systems (macOS, Windows):
/// resolved, separators unified, lowercased there; unchanged elsewhere (Codex
/// `windows-sandbox-rs/src/path_normalization.rs` canonical_path_key).
pub fn canonical_path_key(p: &Path) -> String {
    let s = resolve(p).to_string_lossy().into_owned();
    if cfg!(any(target_os = "macos", windows)) { s.replace('\\', "/").to_lowercase() } else { s }
}

/// `p` is `root` or inside it, compared case-insensitively where the file system is
/// (`.GIT/config` is `.git/config` on macOS and Windows). Both sides are already resolved.
pub fn path_within(p: &Path, root: &Path) -> bool {
    if cfg!(any(target_os = "macos", windows)) {
        let fold = |x: &Path| x.to_string_lossy().replace('\\', "/").to_lowercase();
        let (p, r) = (fold(p), fold(root));
        let r = r.trim_end_matches('/');
        p == r || p.starts_with(&format!("{r}/"))
    } else {
        p.starts_with(root)
    }
}

/// Whether `p` or one of its ancestors is a symlink whose target doesn't exist.
/// The gitdir a `.git` pointer file names (`gitdir: <path>`, relative to the file's directory);
/// `None` when it isn't a pointer or the target doesn't exist (Codex `resolve_gitdir_from_file`).
pub fn gitdir_from_file(dot_git: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(dot_git).ok()?;
    let (prefix, raw) = text.trim().split_once(':')?;
    if prefix.trim() != "gitdir" || raw.trim().is_empty() {
        return None;
    }
    let p = dot_git.parent()?.join(raw.trim());
    p.exists().then(|| resolve(&p))
}

pub fn dangling_link(p: &Path) -> bool {
    let mut cur = Some(lexical(p));
    while let Some(c) = cur {
        if let Ok(m) = std::fs::symlink_metadata(&c)
            && m.file_type().is_symlink()
            && std::fs::metadata(&c).is_err()
        {
            return true;
        }
        cur = c.parent().map(Path::to_path_buf);
    }
    false
}
