//! Pure lexical path resolution for a target's path class (`posix` or `windows`).
//!
//! Never inspects the controller's filesystem: a Windows controller resolves paths for a POSIX
//! target using POSIX rules (and vice versa).

use mare_exec::protocol::PathClass;

/// Guess the path class from a declared cwd before the first handshake fills `TargetInfo`.
pub(super) fn guess_path_class(cwd: &str) -> PathClass {
    let b = cwd.as_bytes();
    if cwd.starts_with(r"\\")
        || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
    {
        PathClass::Windows
    } else {
        PathClass::Posix
    }
}

/// Resolve `path` lexically against `base` (and `home` for `~` / `~/...`) under `class`.
pub(super) fn resolve_lexical(class: PathClass, path: &str, base: &str, home: Option<&str>) -> String {
    match class {
        PathClass::Posix => resolve_posix(path, base, home),
        PathClass::Windows => resolve_windows(path, base, home),
    }
}

fn expand_tilde(path: &str, sep_alt: Option<char>, home: Option<&str>) -> Option<String> {
    let home = home.filter(|h| !h.is_empty())?;
    if path == "~" {
        return Some(home.to_owned());
    }
    let rest = path.strip_prefix("~/").or_else(|| sep_alt.and_then(|s| path.strip_prefix('~')?.strip_prefix(s)))?;
    let sep = if sep_alt.is_some() { '\\' } else { '/' };
    let trimmed = home.trim_end_matches(|c| c == '/' || sep_alt == Some(c));
    if trimmed.is_empty() { Some(format!("{sep}{rest}")) } else { Some(format!("{trimmed}{sep}{rest}")) }
}

fn normalize_segments(parts: impl Iterator<Item = String>) -> Vec<String> {
    let mut stack: Vec<String> = Vec::new();
    for part in parts {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            stack.pop();
            continue;
        }
        stack.push(part);
    }
    stack
}

fn normalize_tilde_posix(path: &str) -> Option<String> {
    if path == "~" {
        return Some("~".into());
    }
    let rest = path.strip_prefix("~/")?;
    let stack = normalize_segments(rest.split('/').map(str::to_owned));
    if stack.is_empty() { Some("~".into()) } else { Some(format!("~/{}", stack.join("/"))) }
}

fn normalize_tilde_windows(path: &str) -> Option<String> {
    if path == "~" {
        return Some("~".into());
    }
    let rest = path.strip_prefix("~/").or_else(|| path.strip_prefix(r"~\"))?;
    let stack = normalize_segments(rest.split(['\\', '/']).map(str::to_owned));
    if stack.is_empty() { Some("~".into()) } else { Some(format!("~\\{}", stack.join("\\"))) }
}

fn resolve_posix(path: &str, base: &str, home: Option<&str>) -> String {
    let expanded = expand_tilde(path, None, home);
    let effective = expanded.as_deref().unwrap_or(path);
    if expanded.is_none()
        && let Some(tilde) = normalize_tilde_posix(effective)
    {
        return tilde;
    }
    let joined = if effective.starts_with('/') {
        effective.to_owned()
    } else {
        let base_expanded = expand_tilde(base, None, home);
        let base_eff = base_expanded.as_deref().unwrap_or(base);
        let base_clean = if base_eff.is_empty() { "/" } else { base_eff };
        let joined = if effective.is_empty() {
            base_clean.to_owned()
        } else {
            format!("{}/{}", base_clean.trim_end_matches('/'), effective)
        };
        if base_expanded.is_none()
            && let Some(tilde) = normalize_tilde_posix(&joined)
        {
            return tilde;
        }
        joined
    };
    let is_abs = joined.starts_with('/');
    let stack = normalize_segments(joined.split('/').map(str::to_owned));
    if is_abs {
        if stack.is_empty() { "/".into() } else { format!("/{}", stack.join("/")) }
    } else if stack.is_empty() {
        ".".into()
    } else {
        stack.join("/")
    }
}

/// Split a Windows path into `(root, rest)` when it has a drive or UNC root.
fn split_windows_root(path: &str) -> (Option<String>, &str) {
    let s = path.replace('/', "\\");
    if let Some(rest) = s.strip_prefix("\\\\") {
        let mut parts = rest.splitn(3, '\\');
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        let tail = parts.next().unwrap_or("");
        if !server.is_empty() && !share.is_empty() {
            let root = format!("\\\\{server}\\{share}\\");
            return (Some(root), &path[path.len() - tail.len()..]);
        }
        return (Some("\\\\".into()), &path[2.min(path.len())..]);
    }
    let b = path.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let drive = (b[0] as char).to_ascii_uppercase();
        if b.len() >= 3 && (b[2] == b'\\' || b[2] == b'/') {
            return (Some(format!("{drive}:\\")), &path[3..]);
        }
        return (Some(format!("{drive}:")), &path[2..]);
    }
    if let Some(rest) = path.strip_prefix('\\').or_else(|| path.strip_prefix('/')) {
        return (Some("\\".into()), rest);
    }
    (None, path)
}

fn resolve_windows(path: &str, base: &str, home: Option<&str>) -> String {
    let expanded = expand_tilde(path, Some('\\'), home);
    let effective = expanded.as_deref().unwrap_or(path);
    if expanded.is_none()
        && let Some(tilde) = normalize_tilde_windows(effective)
    {
        return tilde;
    }
    let (root, rest) = split_windows_root(effective);
    let (eff_root, joined_rest) = match root {
        Some(r) => (Some(r), rest.to_owned()),
        None => {
            let base_expanded = expand_tilde(base, Some('\\'), home);
            let base_eff = base_expanded.as_deref().unwrap_or(base);
            if base_expanded.is_none() && (base_eff == "~" || base_eff.starts_with("~/") || base_eff.starts_with(r"~\"))
            {
                let joined = if effective.is_empty() {
                    base_eff.to_owned()
                } else {
                    format!("{}\\{}", base_eff.trim_end_matches(['\\', '/']), effective)
                };
                if let Some(tilde) = normalize_tilde_windows(&joined) {
                    return tilde;
                }
            }
            let (broot, brest) = split_windows_root(base_eff);
            let rest_joined = if effective.is_empty() {
                brest.to_owned()
            } else if brest.is_empty() {
                effective.to_owned()
            } else {
                format!("{brest}\\{effective}")
            };
            (broot, rest_joined)
        }
    };
    let stack = normalize_segments(joined_rest.split(['\\', '/']).map(str::to_owned));
    match eff_root {
        Some(r) if stack.is_empty() => r,
        Some(r) => format!("{r}{}", stack.join("\\")),
        None if stack.is_empty() => ".".into(),
        None => stack.join("\\"),
    }
}
