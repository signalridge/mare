//! A PTY shell moves jobs into separate process groups in its owned session. Treating only
//! the leader's group as the tree leaks those jobs. Enumerate kernel session membership;
//! never infer ownership from a name, user, terminal path, or a caller-supplied group id.
use std::{collections::BTreeMap, io};

#[cfg(target_os = "linux")]
struct ProcStat<'a> {
    state: &'a str,
    pgid: i32,
    sid: u32,
}

#[cfg(target_os = "linux")]
fn parse_stat(stat: &[u8]) -> Option<ProcStat<'_>> {
    let end = stat.iter().rposition(|&b| b == b')')?;
    let fields = std::str::from_utf8(&stat[end + 1..]).ok()?;
    let mut fields = fields.split_whitespace();
    let state = fields.next()?;
    let _parent = fields.next()?;
    let pgid = fields.next()?.parse::<i32>().ok()?;
    let sid = fields.next()?.parse::<u32>().ok()?;
    Some(ProcStat { state, pgid, sid })
}

#[cfg(target_os = "linux")]
fn groups(session: u32) -> io::Result<BTreeMap<i32, i32>> {
    let mut groups = BTreeMap::new();
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else { continue };
        let Ok(stat) = std::fs::read(entry.path().join("stat")) else { continue };
        let Some(parsed) = parse_stat(&stat) else { continue };
        if parsed.sid == session && parsed.state != "Z" && parsed.pgid > 0 {
            groups.insert(parsed.pgid, pid);
        }
    }
    Ok(groups)
}

#[cfg(target_os = "macos")]
fn groups(session: u32) -> io::Result<BTreeMap<i32, i32>> {
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut pids = vec![0i32; count as usize + 1024];
    let got =
        unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), std::mem::size_of_val(pids.as_slice()) as i32) };
    if got < 0 || got as usize >= pids.len() {
        return Err(io::Error::other("incomplete process snapshot"));
    }
    let mut groups = BTreeMap::new();
    for pid in pids.into_iter().take(got as usize) {
        if pid > 0 && unsafe { libc::getsid(pid) } == session as i32 {
            let group = unsafe { libc::getpgid(pid) };
            if group > 0 {
                groups.insert(group, pid);
            }
        }
    }
    Ok(groups)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn groups(_session: u32) -> io::Result<BTreeMap<i32, i32>> {
    Err(io::Error::other("session inspection unsupported"))
}

pub(super) fn alive(session: u32) -> bool {
    // Inspection failure is unknown, never confirmed stopped.
    groups(session).map_or(true, |g| !g.is_empty())
}

#[cfg(target_os = "linux")]
pub(super) fn tree_alive(root: u32) -> io::Result<bool> {
    tree_alive_in(std::path::Path::new("/proc"), root)
}

#[cfg(target_os = "linux")]
fn stat_alive(stat_path: &std::path::Path, root: u32, root_pgid: Option<i32>) -> bool {
    let stat = match std::fs::read(stat_path) {
        Ok(stat) => stat,
        Err(err) if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ESRCH) => return false,
        // Non-NotFound read errors (e.g. PermissionDenied) mean we cannot prove the process is outside the tree.
        Err(_) => return true,
    };
    let Some(parsed) = parse_stat(&stat) else {
        return true;
    };
    parsed.state != "Z" && (parsed.sid == root || root_pgid == Some(parsed.pgid))
}

#[cfg(target_os = "linux")]
fn tree_alive_in(proc_dir: &std::path::Path, root: u32) -> io::Result<bool> {
    let root_pgid = i32::try_from(root).ok();
    for entry in std::fs::read_dir(proc_dir)? {
        let entry = entry?;
        let Some(_pid) = entry.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else { continue };
        if stat_alive(&entry.path().join("stat"), root, root_pgid) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn signal(session: u32, signal: i32) -> io::Result<()> {
    let groups = groups(session)?;
    let mut first_error = None;
    for (pgid, member) in groups {
        // Recheck kernel identity immediately before each group signal.
        if unsafe { libc::getsid(member) } != session as i32 || unsafe { libc::getpgid(member) } != pgid {
            continue;
        }
        if unsafe { libc::kill(-pgid, signal) } != 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::ESRCH) {
                first_error.get_or_insert(e);
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::tree_alive_in;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn tree_alive_treats_unreadable_or_malformed_stat_as_live_and_not_found_or_zombie_as_dead() {
        let dir = tempfile::tempdir().unwrap();
        let proc_dir = dir.path();

        // 1. PermissionDenied on /proc/<pid>/stat must be treated conservatively as live (true).
        let pid_unreadable = proc_dir.join("100");
        std::fs::create_dir(&pid_unreadable).unwrap();
        let stat_unreadable = pid_unreadable.join("stat");
        std::fs::write(&stat_unreadable, b"100 (other) S 1 999 999 0").unwrap();
        std::fs::set_permissions(&stat_unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        let res_perm = tree_alive_in(proc_dir, 42);
        std::fs::set_permissions(&stat_unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(res_perm.unwrap(), "PermissionDenied reading /proc/<pid>/stat must not report exited");
        std::fs::remove_dir_all(&pid_unreadable).unwrap();

        // 2. Malformed /proc/<pid>/stat must be treated conservatively as live (true).
        let pid_malformed = proc_dir.join("101");
        std::fs::create_dir(&pid_malformed).unwrap();
        std::fs::write(pid_malformed.join("stat"), b"101 (broken").unwrap();
        assert!(tree_alive_in(proc_dir, 42).unwrap(), "malformed stat must not report exited");
        std::fs::remove_dir_all(&pid_malformed).unwrap();

        // 3. NotFound (directory without stat) and Zombie ('Z') matching root must return false.
        let pid_vanished = proc_dir.join("102");
        std::fs::create_dir(&pid_vanished).unwrap();
        let pid_zombie = proc_dir.join("103");
        std::fs::create_dir(&pid_zombie).unwrap();
        std::fs::write(pid_zombie.join("stat"), b"103 (zomb) Z 1 42 42 0").unwrap();
        assert!(!tree_alive_in(proc_dir, 42).unwrap(), "NotFound stat and Z zombie must report not live");

        // 4. Live process matching root sid/pgid returns true.
        let pid_live = proc_dir.join("104");
        std::fs::create_dir(&pid_live).unwrap();
        std::fs::write(pid_live.join("stat"), b"104 (worker) S 1 42 42 0").unwrap();
        assert!(tree_alive_in(proc_dir, 42).unwrap(), "live member must report true");
    }
}
