//! Peer-session registry (SPEC §5.11): every interactive session that serves RPC on its local
//! socket registers itself as `<state>/peers/<pid>.json`. This module reads the registry (dropping
//! entries whose process is gone) and holds this process's own entry; the frontend (mare-cli
//! `peer.rs`) writes it. Lua: `mare.peers.list()` / `mare.peers.self()` for the `peers` plugin.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use mlua::{Lua, Table};
use serde_json::Value;

/// This session's registry entry, once registered.
static SELF: Mutex<Option<Value>> = Mutex::new(None);

pub fn dir() -> PathBuf {
    mare_shared::paths::state_dir().join("peers")
}

pub fn json_path(pid: u32) -> PathBuf {
    dir().join(format!("{pid}.json"))
}

pub fn socket_path(pid: u32) -> PathBuf {
    dir().join(format!("{pid}.sock"))
}

/// Is a process with this pid still running?
pub fn alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // signal 0: existence check; EPERM still means "exists"
        let r = unsafe { libc::kill(pid as libc::pid_t, 0) };
        r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

fn remove_entry_in(d: &Path, pid: u32) {
    let _ = std::fs::remove_file(d.join(format!("{pid}.json")));
    let _ = std::fs::remove_file(d.join(format!("{pid}.sock")));
}

/// All registered sessions (this one included), sorted by pid. Entries of dead processes are
/// removed on the way (with their socket).
pub fn list() -> Vec<Value> {
    list_in(&dir())
}

fn list_in(d: &Path) -> Vec<Value> {
    let mut out = vec![];
    let Ok(rd) = std::fs::read_dir(d) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let Some(pid) = p.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u32>().ok()) else { continue };
        if !alive(pid) {
            remove_entry_in(d, pid);
            continue;
        }
        if let Some(v) = std::fs::read_to_string(&p).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
            out.push(v);
        }
    }
    out.sort_by_key(|v| v.get("pid").and_then(Value::as_u64).unwrap_or(0));
    out
}

/// Write (or rewrite) this session's entry atomically and remember it.
pub fn write_self(entry: &Value) -> std::io::Result<()> {
    let pid = std::process::id();
    let p = json_path(pid);
    // never write a registry file into a directory that isn't ours and private
    ensure_dir()?;
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(entry)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &p)?;
    *SELF.lock().unwrap() = Some(entry.clone());
    Ok(())
}

/// Remove this session's entry and socket (on shutdown).
pub fn unregister_self() {
    if SELF.lock().unwrap().take().is_some() {
        remove_entry_in(&dir(), std::process::id());
    }
}

pub fn self_entry() -> Option<Value> {
    SELF.lock().unwrap().clone()
}

/// This session's peer token (from its registry entry), once registered.
pub fn self_token() -> Option<String> {
    SELF.lock().unwrap().as_ref().and_then(|v| v.get("token")).and_then(Value::as_str).map(str::to_string)
}

/// A fresh random token for the registry entry (122+122 bits from the OS RNG via uuid v4).
pub fn new_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

/// Create (or check) the registry directory: mode 0700, a real directory (not a symlink) owned by
/// this user. Any failure — including a failed chmod — means the session must not listen (SPEC
/// §5.11; Codex `uds`, Claude Code's shared-directory hardening).
pub fn ensure_dir() -> std::io::Result<PathBuf> {
    let d = dir();
    ensure_private_dir(&d)?;
    Ok(d)
}

fn ensure_private_dir(d: &Path) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    match std::fs::symlink_metadata(d) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(Error::new(ErrorKind::PermissionDenied, format!("{} is a symlink", d.display())));
        }
        Ok(m) if !m.is_dir() => {
            return Err(Error::new(ErrorKind::AlreadyExists, format!("{} is not a directory", d.display())));
        }
        Ok(_m) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let me = unsafe { libc::geteuid() };
                if _m.uid() != me {
                    return Err(Error::new(
                        ErrorKind::PermissionDenied,
                        format!("{} belongs to uid {} (not {me})", d.display(), _m.uid()),
                    ));
                }
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => std::fs::create_dir_all(d)?,
        Err(e) => return Err(e),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Where a peer connection comes from, established from the socket's peer credentials — never
/// from what the peer says about itself.
#[derive(Clone, Debug)]
pub enum PeerSource {
    /// a registered mare session: its registry name and pid
    Session { name: String, pid: u32 },
    /// same user, but not provably a registered mare session (reason)
    Unverified(String),
    /// a registered pid whose executable can't be read (e.g. Linux `PR_SET_DUMPABLE=0`, which
    /// mare's own hardening sets): becomes `Session` only if the peer presents that registry
    /// entry's token as its `senderToken` ([`PeerSource::confirm`])
    Pending { name: String, pid: u32 },
}

impl PeerSource {
    pub fn session(&self) -> Option<(&str, u32)> {
        match self {
            Self::Session { name, pid } => Some((name, *pid)),
            Self::Unverified(_) | Self::Pending { .. } => None,
        }
    }

    /// Resolve `Pending` with the sender's own registry token (constant-time compare against the
    /// token in that pid's registry entry); other states are unchanged.
    pub fn confirm(self, sender_token: Option<&str>) -> Self {
        let Self::Pending { name, pid } = self else { return self };
        let expected = list()
            .into_iter()
            .find(|e| e.get("pid").and_then(Value::as_u64) == Some(pid as u64))
            .and_then(|e| e.get("token").and_then(Value::as_str).map(str::to_string));
        match (sender_token, expected) {
            (Some(t), Some(exp)) if token_matches(t, &exp) => Self::Session { name, pid },
            (None, _) => Self::Unverified(format!("executable of pid {pid} unreadable and no sender token presented")),
            _ => Self::Unverified(format!("sender token does not match the registry entry of pid {pid}")),
        }
    }

    /// Why this source isn't a verified session (empty for `Session`).
    pub fn reason(&self) -> String {
        match self {
            Self::Session { .. } => String::new(),
            Self::Unverified(w) => w.clone(),
            Self::Pending { pid, .. } => format!("executable of pid {pid} unreadable; sender token required"),
        }
    }
}

/// Executable of a running process.
pub fn exe_of(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/exe")).ok()
    }
    #[cfg(target_os = "macos")]
    {
        let mut buf = vec![0u8; 4096];
        let n = unsafe { libc::proc_pidpath(pid as libc::c_int, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if n <= 0 {
            return None;
        }
        buf.truncate(n as usize);
        String::from_utf8(buf).ok().map(PathBuf::from)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Is `exe` a mare binary? The same file as this process, or a binary named `mare`.
fn is_mare_exe(exe: &Path) -> bool {
    let canon = |p: &Path| dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if let Ok(me) = std::env::current_exe()
        && canon(&me) == canon(exe)
    {
        return true;
    }
    matches!(exe.file_name().and_then(|n| n.to_str()), Some("mare" | "mare.exe"))
}

/// Classify a connected peer from its credentials (uid already checked by the caller): the pid
/// must belong to a registered session whose executable is mare (jcode `desktop_selfdev` uid +
/// executable check, Codex `ide_context` peer credentials).
pub fn source_of(pid: Option<u32>) -> PeerSource {
    let Some(pid) = pid else { return PeerSource::Unverified("the peer's pid is unavailable".into()) };
    let Some(entry) = list().into_iter().find(|e| e.get("pid").and_then(Value::as_u64) == Some(pid as u64)) else {
        return PeerSource::Unverified(format!("pid {pid} is not a registered mare session"));
    };
    match exe_of(pid) {
        Some(exe) if is_mare_exe(&exe) => {
            PeerSource::Session { name: entry.get("name").and_then(Value::as_str).unwrap_or("mare").to_string(), pid }
        }
        Some(exe) => PeerSource::Unverified(format!("pid {pid} runs {}, not mare", exe.display())),
        None => {
            PeerSource::Pending { name: entry.get("name").and_then(Value::as_str).unwrap_or("mare").to_string(), pid }
        }
    }
}

/// How this platform establishes a connecting peer's identity (SPEC §5.11), shown by
/// `peer.info` and in the registry entry:
/// - `"exe"` (macOS): pid from the socket credentials, registered, and its executable is mare;
/// - `"registry-token"` (Linux): mare processes are non-dumpable (startup hardening), so their
///   executable can't be read; the pid must be registered and the peer must present that entry's
///   token. Proves only "same user and registered", not "a mare program";
/// - `"registry-token"` also on Windows: the pid comes from GetNamedPipeClientProcessId (the pipe
///   DACL admits only the same user), and the executable isn't checked;
/// - `"none"` elsewhere: no peer credentials; every peer is unverified.
pub fn identity_check() -> &'static str {
    if cfg!(target_os = "macos") {
        "exe"
    } else if cfg!(any(unix, windows)) {
        "registry-token"
    } else {
        "none"
    }
}

/// Constant-time comparison of a presented token with the expected one.
pub fn token_matches(presented: &str, expected: &str) -> bool {
    let (a, b) = (presented.as_bytes(), expected.as_bytes());
    if a.len() != b.len() || b.is_empty() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    // list() -> { {name, pid, cwd, socket, token, status, started}, ... } (dead sessions pruned;
    // `token` is what a peer presents in `initialize` to connect)
    t.set("list", lua.create_function(|lua, ()| mare_shared::lua::json_to_lua(lua, &Value::Array(list())))?)?;
    // self() -> this session's entry, or nil when it isn't registered as a peer
    t.set(
        "self",
        lua.create_function(|lua, ()| match self_entry() {
            Some(v) => mare_shared::lua::json_to_lua(lua, &v),
            None => Ok(mlua::Value::Nil),
        })?,
    )?;
    t.set("dir", lua.create_function(|_, ()| Ok(dir().to_string_lossy().into_owned()))?)?;
    mare.set("peers", t)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_compare_exactly() {
        let t = new_token();
        assert_eq!(t.len(), 64);
        assert!(token_matches(&t, &t));
        assert!(!token_matches(&t[..63], &t));
        assert!(!token_matches("", ""));
        assert!(!token_matches(&new_token(), &t));
    }

    #[cfg(unix)]
    #[test]
    fn registry_dir_must_be_a_private_real_directory() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let ok = d.path().join("peers");
        ensure_private_dir(&ok).unwrap();
        assert_eq!(std::fs::metadata(&ok).unwrap().permissions().mode() & 0o777, 0o700);
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&ok, &link).unwrap();
        assert!(ensure_private_dir(&link).is_err(), "a symlinked registry dir is refused");
    }

    #[test]
    fn pending_needs_the_matching_sender_token() {
        // this pid has no registry entry here: no token can confirm it
        let me = std::process::id();
        let p = || PeerSource::Pending { name: "x".into(), pid: me };
        assert!(matches!(p().confirm(None), PeerSource::Unverified(_)));
        assert!(matches!(p().confirm(Some(&new_token())), PeerSource::Unverified(_)));
        // verified and unverified sources are unchanged by confirm
        let s = PeerSource::Session { name: "x".into(), pid: me };
        assert!(s.confirm(None).session().is_some());
    }

    #[test]
    fn this_process_is_not_a_registered_session() {
        // the test binary is not mare and not registered: never a verified source
        assert!(matches!(source_of(Some(std::process::id())), PeerSource::Unverified(_)));
        assert!(matches!(source_of(None), PeerSource::Unverified(_)));
    }

    #[test]
    fn dead_entries_are_pruned() {
        let d = tempfile::tempdir().unwrap();
        let me = std::process::id();
        std::fs::write(d.path().join(format!("{me}.json")), format!(r#"{{"pid":{me}}}"#)).unwrap();
        // pid near the top of the range: not running
        std::fs::write(d.path().join("4194300.json"), r#"{"pid":4194300}"#).unwrap();
        let l = list_in(d.path());
        assert_eq!(l.len(), 1);
        assert_eq!(l[0]["pid"], me);
    }
}
