//! Capability SIDs of the writable roots and their ACL grants.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::temp::{TempGrant, dunce_canonical, temp_grant};
#[cfg(windows)]
use super::win;

fn sid_parts(domain: &[u8], path: &Path) -> Result<(u32, u32), String> {
    let mut h = Sha256::new();
    h.update(domain);
    // one identity per directory however it's spelled (`C:\\Repo` = `c:\\repo`)
    h.update(
        crate::realpath::canonical_path_key(path).map_err(|e| format!("cannot resolve sandbox path: {e}"))?.as_bytes(),
    );
    let d = h.finalize();
    let word = |i: usize| u32::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
    // 30-bit subauthorities, never 0 (dsh's shape)
    Ok(((word(0) % ((1 << 30) - 1)) + 1, (word(4) % ((1 << 30) - 1)) + 1))
}

/// The write identity of a workspace (or extra writable) root: deterministic per canonical path.
pub fn workspace_write_sid(root: &Path) -> Result<String, String> {
    let (a, b) = sid_parts(b"", root)?;
    Ok(format!("S-1-4-{a}-{b}"))
}

/// The write identity of one private temp directory (its random path is the identity; the third
/// subauthority keeps it apart from every workspace SID).
pub fn temp_write_sid(dir: &Path) -> Result<String, String> {
    let (a, b) = sid_parts(b"temp\0", dir)?;
    Ok(format!("S-1-4-{a}-{b}-1"))
}

/// Independent identity for enhanced read-only invocations in one parent process (Codex readonly capability).
/// No filesystem write ACE is ever installed for this SID; the distinct suffix also keeps it
/// outside workspace and private-temp capability namespaces.
pub fn readonly_capability_sid() -> String {
    static SID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SID.get_or_init(|| {
        let random = uuid::Uuid::new_v4().as_u128();
        let a = ((random as u32) % ((1 << 30) - 1)) + 1;
        let b = (((random >> 32) as u32) % ((1 << 30) - 1)) + 1;
        format!("S-1-4-{a}-{b}-2")
    })
    .clone()
}

/// Materialize only the explicitly writable roots; do not add a private temporary grant.
pub(crate) fn prepare_root_grants(roots: &[PathBuf]) -> Result<Vec<String>, String> {
    let mut sids = vec![];
    for root in roots {
        let sid = workspace_write_sid(root)?;
        grant_once(root, &sid)?;
        sids.push(sid);
    }
    Ok(sids)
}

/// Materialize workspace roots and the permitted private temp capability (dsh's session grant).
pub fn prepare_grants(roots: &[PathBuf], temp: &Path) -> Result<Vec<String>, String> {
    let how = temp_grant(roots, &dunce_canonical(&std::env::temp_dir())?, temp)?;
    let mut sids = prepare_root_grants(roots)?;
    match how {
        TempGrant::Isolated => {
            let sid = temp_write_sid(temp)?;
            grant_once(temp, &sid)?;
            sids.push(sid);
        }
        // the root's inheritable ACE already covers the private directory; stating the root's
        // own identity there too keeps it writable even if an ACL between the root and %TEMP%
        // blocks inheritance — still the root's grant, nothing separately revocable
        TempGrant::Shared(root) => grant_once(temp, &workspace_write_sid(&root)?)?,
    }
    Ok(sids)
}

/// Grants already verified in this process (the DACL check is cheap, the rewrite is not).
fn grant_once(path: &Path, sid: &str) -> Result<(), String> {
    use std::collections::HashSet;
    use std::sync::Mutex;
    static DONE: Mutex<Option<HashSet<(PathBuf, String)>>> = Mutex::new(None);
    let key = (path.to_path_buf(), sid.to_string());
    if DONE.lock().unwrap().get_or_insert_with(HashSet::new).contains(&key) {
        return Ok(());
    }
    #[cfg(windows)]
    win::grant_write(path, sid)?;
    #[cfg(not(windows))]
    let _ = (path, sid);
    DONE.lock().unwrap().get_or_insert_with(HashSet::new).insert(key);
    Ok(())
}
