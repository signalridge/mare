//! A PTY shell moves jobs into separate process groups in its owned session. Treating only
//! the leader's group as the tree leaks those jobs. Enumerate kernel session membership;
//! never infer ownership from a name, user, terminal path, or a caller-supplied group id.
use std::{collections::BTreeMap, io};

#[cfg(target_os = "linux")]
fn groups(session: u32) -> io::Result<BTreeMap<i32, i32>> {
    let mut groups = BTreeMap::new();
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else { continue };
        let Ok(stat) = std::fs::read(entry.path().join("stat")) else { continue };
        let Some(end) = stat.iter().rposition(|&b| b == b')') else { continue };
        let Ok(fields) = std::str::from_utf8(&stat[end + 1..]) else { continue };
        let mut fields = fields.split_whitespace();
        let state = fields.next();
        let _parent = fields.next();
        let pgid = fields.next().and_then(|s| s.parse::<i32>().ok());
        let sid = fields.next().and_then(|s| s.parse::<u32>().ok());
        if sid == Some(session)
            && state != Some("Z")
            && let Some(pgid) = pgid
            && pgid > 0
        {
            groups.insert(pgid, pid);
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
    let root_pgid = i32::try_from(root).ok();
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(_pid) = entry.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else { continue };
        let Ok(stat) = std::fs::read(entry.path().join("stat")) else { continue };
        let Some(end) = stat.iter().rposition(|&b| b == b')') else { continue };
        let Ok(fields) = std::str::from_utf8(&stat[end + 1..]) else { continue };
        let mut fields = fields.split_whitespace();
        let state = fields.next();
        let _parent = fields.next();
        let pgid = fields.next().and_then(|s| s.parse::<i32>().ok());
        let sid = fields.next().and_then(|s| s.parse::<u32>().ok());
        if state != Some("Z") && (sid == Some(root) || (root_pgid.is_some() && pgid == root_pgid)) {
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
