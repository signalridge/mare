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
pub fn resolve(p: &Path) -> std::io::Result<PathBuf> {
    Ok(mare_shared::paths::resolve_path(p)?.physical)
}

/// Case-folding key for comparing paths on case-insensitive file systems (macOS, Windows):
/// resolved, separators unified, lowercased there; unchanged elsewhere (Codex
/// `windows-sandbox-rs/src/path_normalization.rs` canonical_path_key).
pub fn canonical_path_key(p: &Path) -> std::io::Result<String> {
    let s = resolve(p)?.to_string_lossy().into_owned();
    Ok(if cfg!(windows) { s.replace('\\', "/").to_lowercase() } else { s })
}

fn normalize_within_path(s: &str, windows: bool, fold_case: bool) -> String {
    let mut norm = if windows { s.replace('\\', "/") } else { s.to_owned() };
    if fold_case {
        norm = norm.to_lowercase();
    }
    while norm.ends_with('/') && norm.len() > 1 {
        if windows && norm.len() == 3 && norm.as_bytes()[1] == b':' {
            break;
        }
        norm.pop();
    }
    norm
}

fn path_within_normalized(p: &Path, root: &Path, windows: bool, fold_case: bool) -> bool {
    let p = normalize_within_path(&p.to_string_lossy(), windows, fold_case);
    let r = normalize_within_path(&root.to_string_lossy(), windows, fold_case);
    if r.is_empty() {
        return p.is_empty();
    }
    p == r
        || if r == "/" || (windows && r.len() == 3 && r.ends_with(":/")) {
            p.starts_with(&r)
        } else {
            p.strip_prefix(&r).is_some_and(|rest| rest.starts_with('/'))
        }
}

/// `p` is `root` or inside it, normalizing trailing slashes on both sides and folding case when
/// required by the platform or `conservative` mode.
pub fn path_within_with(p: &Path, root: &Path, conservative: bool) -> bool {
    let fold_case = cfg!(windows) || (cfg!(target_os = "macos") && conservative);
    path_within_normalized(p, root, cfg!(windows), fold_case)
}

/// `p` is `root` or inside it, compared case-insensitively where the file system is
/// (`.GIT/config` is `.git/config` on macOS and Windows). Both sides are already resolved.
pub fn path_within(p: &Path, root: &Path) -> bool {
    path_within_with(p, root, true)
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
    resolve(&p).ok().filter(|p| p.exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_within_handles_trailing_slashes_and_case_folding() {
        assert!(path_within_with(Path::new("/ws/docs"), Path::new("/ws/docs/"), false));
        assert!(path_within_with(Path::new("/ws/docs/"), Path::new("/ws/docs"), false));
        assert!(path_within_with(Path::new("/ws/docs/a.md"), Path::new("/ws/docs/"), false));
        assert!(path_within_with(Path::new("/"), Path::new("/"), false));
        assert!(!path_within_with(Path::new("/ws/docs2"), Path::new("/ws/docs/"), false));

        assert!(path_within_normalized(Path::new(r"C:\WS\Docs\"), Path::new("c:/ws/docs/"), true, true));
        assert!(path_within_normalized(Path::new(r"C:\ws"), Path::new(r"C:\"), true, true));
        assert!(!path_within_normalized(Path::new(r"C:\ws2"), Path::new(r"C:\ws\"), true, true));
    }
}
