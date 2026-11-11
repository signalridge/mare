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
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    let mut pending: std::collections::VecDeque<std::ffi::OsString> = std::collections::VecDeque::new();
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::Prefix(_) | Component::RootDir => out.push(c.as_os_str()),
            other => pending.push_back(other.as_os_str().to_os_string()),
        }
    }
    let mut hops = 0;
    let mut missing = false; // once a component doesn't exist, the rest is lexical
    while let Some(name) = pending.pop_front() {
        if name == "." {
            continue;
        }
        if name == ".." {
            out.pop();
            continue;
        }
        let cand = out.join(&name);
        if missing {
            out = cand;
            continue;
        }
        match std::fs::symlink_metadata(&cand) {
            Ok(m) if m.file_type().is_symlink() => {
                hops += 1;
                let Ok(target) = std::fs::read_link(&cand) else {
                    out = cand;
                    continue;
                };
                if hops > 40 {
                    // a link loop: leave it to the kernel (it fails with ELOOP)
                    out = cand;
                    continue;
                }
                // splice the target's components in front of what's left
                let mut front: Vec<std::ffi::OsString> = vec![];
                if target.is_absolute() {
                    out = PathBuf::new();
                    for c in target.components() {
                        match c {
                            Component::Prefix(_) | Component::RootDir => out.push(c.as_os_str()),
                            other => front.push(other.as_os_str().to_os_string()),
                        }
                    }
                } else {
                    front.extend(target.components().map(|c| c.as_os_str().to_os_string()));
                }
                for f in front.into_iter().rev() {
                    pending.push_front(f);
                }
            }
            Ok(_) => out = cand,
            Err(_) => {
                missing = true;
                out = cand;
            }
        }
    }
    // the same spelling canonicalize gives (macOS /private/var, Windows without \\?\)
    dunce::canonicalize(&out).unwrap_or(out)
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
