//! `mare bg` session listing, target resolution and attach dispatch.

use std::io::{self, IsTerminal, Write};
use std::path::Path;

use super::frame::Info;
use super::relay;

const USAGE_OR_NOT_FOUND: i32 = 2;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ResolveError<'a> {
    NotFound,
    Ambiguous(Vec<&'a Info>),
}

/// Resolve `TARGET` against live sessions: exact pid, then exact name, then exact session id,
/// then unique session id prefix.
pub(super) fn resolve_target<'a>(sessions: &'a [Info], target: &str) -> Result<&'a Info, ResolveError<'a>> {
    if let Ok(pid) = target.parse::<u32>()
        && let Some(found) = sessions.iter().find(|s| s.pid == pid)
    {
        return Ok(found);
    }
    let pick = |matches: Vec<&'a Info>| match matches.len() {
        1 => Ok(matches[0]),
        0 => Err(ResolveError::NotFound),
        _ => Err(ResolveError::Ambiguous(matches)),
    };
    let by_name: Vec<_> = sessions.iter().filter(|s| s.name.as_deref() == Some(target)).collect();
    if !by_name.is_empty() {
        return pick(by_name);
    }
    let by_id: Vec<_> = sessions.iter().filter(|s| s.session_id.as_deref() == Some(target)).collect();
    if !by_id.is_empty() {
        return pick(by_id);
    }
    let by_prefix: Vec<_> =
        sessions.iter().filter(|s| s.session_id.as_deref().is_some_and(|id| id.starts_with(target))).collect();
    pick(by_prefix)
}

/// With no TARGET: pick the only detached session in `cwd`.
pub(super) fn resolve_no_target<'a>(sessions: &'a [Info], cwd: &Path) -> Option<&'a Info> {
    let want = dunce::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let matches: Vec<_> = sessions
        .iter()
        .filter(|s| !s.attached)
        .filter(|s| {
            let have = Path::new(&s.cwd);
            let have = dunce::canonicalize(have).unwrap_or_else(|_| have.to_path_buf());
            have == want
        })
        .collect();
    (matches.len() == 1).then(|| matches[0])
}

/// Query every socket in `dir`, pruning stale sockets whose process is gone.
pub(super) fn list_in(dir: &Path) -> Vec<Info> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut sessions = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("sock") {
            continue;
        }
        let Some(pid) = path.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        match relay::query_socket(&path, pid) {
            Ok(Some(info)) => sessions.push(info),
            Ok(None) => {}
            Err(e) => {
                let _ = writeln!(io::stderr(), "mare: warning: could not query session {pid}: {e}");
            }
        }
    }
    sessions.sort_by_key(|s| (s.started_at_ms, s.pid));
    sessions
}

pub(super) fn print_table(sessions: &[Info], out: &mut impl Write) -> io::Result<()> {
    if sessions.is_empty() {
        return writeln!(out, "No detachable sessions.");
    }
    let name_w = sessions.iter().map(|s| s.name.as_deref().unwrap_or("-").len()).max().unwrap_or(0).max(4);
    let pid_w = sessions.iter().map(|s| s.pid.to_string().len()).max().unwrap_or(0).max(3);
    let status_w = sessions.iter().map(|s| s.status.len()).max().unwrap_or(0).max(6);
    let att_w = 8;
    let cwd_w = sessions.iter().map(|s| s.cwd.len()).max().unwrap_or(0).max(3);
    writeln!(
        out,
        "{:<name_w$}  {:<pid_w$}  {:<status_w$}  {:<att_w$}  {:<cwd_w$}  SESSION",
        "NAME", "PID", "STATUS", "ATTACHED", "CWD"
    )?;
    for s in sessions {
        let name = s.name.as_deref().unwrap_or("-");
        let attached = if s.attached { "yes" } else { "no" };
        let session = s.session_id.as_deref().unwrap_or("-");
        writeln!(
            out,
            "{:<name_w$}  {:<pid_w$}  {:<status_w$}  {:<att_w$}  {:<cwd_w$}  {}",
            name, s.pid, s.status, attached, s.cwd, session
        )?;
    }
    Ok(())
}

pub(super) fn report_ambiguous(target: &str, matches: &[&Info]) {
    let mut err = io::stderr();
    let _ = writeln!(err, "mare: {target:?} matches multiple detachable sessions:");
    for s in matches {
        let name = s.name.as_deref().unwrap_or("-");
        let session = s.session_id.as_deref().unwrap_or("-");
        let _ = writeln!(err, "  pid {}  name {name}  cwd {}  session {session}", s.pid, s.cwd);
    }
}

/// `mare bg attach [TARGET]`.
pub(super) fn attach(target: Option<&str>) -> i32 {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        eprintln!("mare: `mare bg attach` needs a terminal");
        return USAGE_OR_NOT_FOUND;
    }
    let self_pid = std::env::var(super::SELF_ENV).ok();
    let Some(raw) = target else {
        let cwd = std::env::current_dir().unwrap_or_default();
        let sessions = list_in(&mare_shared::paths::attach_dir());
        let Some(chosen) = resolve_no_target(&sessions, &cwd) else {
            let _ = print_table(&sessions, &mut io::stderr());
            return USAGE_OR_NOT_FOUND;
        };
        return relay::attach(chosen.pid);
    };
    if self_pid.as_deref() == Some(raw) {
        eprintln!("mare: cannot attach a session to itself");
        return USAGE_OR_NOT_FOUND;
    }
    let sessions = list_in(&mare_shared::paths::attach_dir());
    match resolve_target(&sessions, raw) {
        Ok(found) => relay::attach(found.pid),
        Err(ResolveError::Ambiguous(matches)) => {
            report_ambiguous(raw, &matches);
            USAGE_OR_NOT_FOUND
        }
        Err(ResolveError::NotFound) => {
            // If a socket exists for a numeric pid that could not be queried (e.g. version
            // mismatch), let `relay::attach` report the real reason.
            if let Ok(pid) = raw.parse::<u32>()
                && super::socket_path(pid).exists()
            {
                return relay::attach(pid);
            }
            if raw.parse::<u32>().is_ok() {
                eprintln!("mare: no detachable session with pid {raw}");
            } else {
                eprintln!("mare: no detachable session matching {raw:?}");
            }
            USAGE_OR_NOT_FOUND
        }
    }
}

/// `mare bg` / `mare bg list [--json]`.
pub(super) fn list(json: bool) -> i32 {
    let sessions = list_in(&mare_shared::paths::attach_dir());
    if json {
        match serde_json::to_string_pretty(&sessions) {
            Ok(text) => {
                let _ = writeln!(io::stdout(), "{text}");
                0
            }
            Err(e) => {
                eprintln!("mare: cannot format session list: {e}");
                1
            }
        }
    } else {
        let _ = print_table(&sessions, &mut io::stdout());
        0
    }
}

/// `mare bg stop <TARGET>`.
pub(super) fn stop(target: &str) -> i32 {
    let sessions = list_in(&mare_shared::paths::attach_dir());
    match resolve_target(&sessions, target) {
        Ok(found) => {
            let label = found.name.as_deref().unwrap_or(target);
            relay::stop_socket(found.pid, label)
        }
        Err(ResolveError::Ambiguous(matches)) => {
            report_ambiguous(target, &matches);
            USAGE_OR_NOT_FOUND
        }
        Err(ResolveError::NotFound) => {
            if let Ok(pid) = target.parse::<u32>()
                && super::socket_path(pid).exists()
            {
                return relay::stop_socket(pid, target);
            }
            if target.parse::<u32>().is_ok() {
                eprintln!("mare: no detachable session with pid {target}");
            } else {
                eprintln!("mare: no detachable session matching {target:?}");
            }
            USAGE_OR_NOT_FOUND
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(pid: u32, name: Option<&str>, cwd: &str, session_id: Option<&str>, attached: bool) -> Info {
        Info {
            name: name.map(str::to_string),
            pid,
            cwd: cwd.to_string(),
            session_id: session_id.map(str::to_string),
            title: None,
            status: "idle".into(),
            attached,
            started_at_ms: 0,
            version: "1.0.0".into(),
        }
    }

    #[test]
    fn target_resolves_by_pid_name_id_prefix_and_reports_ambiguity() {
        let sessions = vec![
            info(101, Some("alpha"), "/a", Some("sess-aaaa-1111"), false),
            info(202, Some("dup"), "/b", Some("sess-bbbb-2222"), false),
            info(303, Some("dup"), "/c", Some("sess-bbbb-3333"), true),
        ];
        assert_eq!(resolve_target(&sessions, "101").unwrap().pid, 101);
        assert_eq!(resolve_target(&sessions, "alpha").unwrap().pid, 101);
        assert_eq!(resolve_target(&sessions, "sess-bbbb-2222").unwrap().pid, 202);
        assert_eq!(resolve_target(&sessions, "sess-a").unwrap().pid, 101);
        assert_eq!(resolve_target(&sessions, "sess-bbbb-3").unwrap().pid, 303);
        assert_eq!(resolve_target(&sessions, "missing"), Err(ResolveError::NotFound));

        let dup = resolve_target(&sessions, "dup").unwrap_err();
        match dup {
            ResolveError::Ambiguous(ms) => {
                assert_eq!(ms.iter().map(|s| s.pid).collect::<Vec<_>>(), vec![202, 303]);
            }
            other => panic!("expected ambiguous, got {other:?}"),
        }
        let pref = resolve_target(&sessions, "sess-bbbb").unwrap_err();
        match pref {
            ResolveError::Ambiguous(ms) => {
                assert_eq!(ms.iter().map(|s| s.pid).collect::<Vec<_>>(), vec![202, 303]);
            }
            other => panic!("expected ambiguous, got {other:?}"),
        }
    }

    #[test]
    fn no_target_selects_the_only_detached_session_in_cwd() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let a = dir_a.path().to_string_lossy().into_owned();
        let b = dir_b.path().to_string_lossy().into_owned();

        let one = vec![info(10, Some("a"), &a, None, false), info(20, Some("b"), &a, None, true)];
        assert_eq!(resolve_no_target(&one, dir_a.path()).map(|s| s.pid), Some(10));
        assert_eq!(resolve_no_target(&one, dir_b.path()), None);

        let two = vec![info(10, Some("a"), &a, None, false), info(20, Some("b"), &a, None, false)];
        assert_eq!(resolve_no_target(&two, dir_a.path()), None);

        let other = vec![info(30, Some("c"), &b, None, false)];
        assert_eq!(resolve_no_target(&other, dir_a.path()), None);
    }

    #[test]
    fn stale_socket_of_exited_process_is_pruned_and_live_pid_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();

        let mut child = std::process::Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
        let dead_pid = child.id();
        assert!(child.wait().unwrap().success());
        let stale = dir.path().join(format!("{dead_pid}.sock"));
        drop(UnixListener::bind(&stale).unwrap());
        std::fs::set_permissions(&stale, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(stale.exists());

        let live_pid = std::process::id();
        let live_refused = dir.path().join(format!("{live_pid}.sock"));
        drop(UnixListener::bind(&live_refused).unwrap());
        std::fs::set_permissions(&live_refused, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(live_refused.exists());

        let sessions = list_in(dir.path());
        assert!(sessions.is_empty());
        assert!(!stale.exists(), "stale socket of exited pid must be removed");
        assert!(live_refused.exists(), "socket whose pid is still alive must not be removed");
    }
}
