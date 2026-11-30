//! The private temp directory and how it gets its write access.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[cfg(windows)]
use super::win;

#[derive(Default)]
struct SessionTempState {
    /// Cached `(raw_temp, canonical_base_key, session_dir)` entries for this process.
    /// Production keeps a constant `%TEMP%` and reuses one entry for the process lifetime;
    /// single-process test runs (`cargo test`) that switch or delete `%TEMP%` between tests get
    /// a valid directory under the active `%TEMP%`.
    entries: Vec<(PathBuf, String, PathBuf)>,
    /// Every session directory created by this process, cleaned up at exit.
    created: Vec<PathBuf>,
    at_exit_registered: bool,
}

static SESSION_TEMP: Mutex<SessionTempState> =
    Mutex::new(SessionTempState { entries: Vec::new(), created: Vec::new(), at_exit_registered: false });

/// Is a process with this pid still running? (Also the peer registry's check on Windows.)
pub(crate) fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    #[cfg(windows)]
    {
        win::pid_alive(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

/// Process creation time token on Windows (`GetProcessTimes` FILETIME as `u64`).
#[cfg(windows)]
pub(crate) fn pid_start_time(pid: u32) -> Option<u64> {
    win::pid_start_time(pid)
}

/// This process's private temp directory (`<temp>/mare-sbx/<pid>-<random>`), created on first
/// use per active temp root. Directories left by processes that are gone are removed then (with
/// them goes the grant their ACL carried).
pub fn session_temp_dir() -> Result<PathBuf, String> {
    let raw_temp = std::env::temp_dir();
    let mut state = SESSION_TEMP.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, _, dir)) = state.entries.iter().find(|(t, _, _)| t == &raw_temp)
        && dir.is_dir()
    {
        return Ok(dir.clone());
    }

    let base = raw_temp.join("mare-sbx");
    std::fs::create_dir_all(&base).map_err(|e| format!("create {}: {e}", base.display()))?;
    let key = crate::realpath::canonical_path_key(&base).map_err(|e| format!("cannot resolve sandbox path: {e}"))?;
    if let Some(entry) = state.entries.iter_mut().find(|(_, k, _)| k == &key)
        && entry.2.is_dir()
    {
        entry.0 = raw_temp;
        return Ok(entry.2.clone());
    }

    if let Ok(rd) = std::fs::read_dir(&base) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let pid = name.split('-').next().and_then(|p| p.parse::<u32>().ok());
            if pid.is_some_and(|p| p != std::process::id() && !pid_alive(p))
                && let Err(error) = std::fs::remove_dir_all(e.path())
                && error.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("mare: remove stale sandbox temp {}: {error}", e.path().display());
            }
        }
    }
    let dir = base.join(format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let dir = dunce_canonical(&dir)?;
    state.entries.retain(|(t, k, _)| t != &raw_temp && k != &key);
    state.entries.push((raw_temp, key, dir.clone()));
    state.created.push(dir.clone());
    if !state.at_exit_registered {
        <crate::platform::Process as crate::platform::ProcessBackend>::at_exit(remove_session_temp);
        state.at_exit_registered = true;
    }
    Ok(dir)
}

extern "C" fn remove_session_temp() {
    let dirs = {
        let mut state = SESSION_TEMP.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.clear();
        std::mem::take(&mut state.created)
    };
    for dir in dirs {
        remove_session_dir(&dir);
    }
}

fn remove_session_dir(dir: &Path) {
    if let Err(error) = std::fs::remove_dir_all(dir) {
        if error.kind() != std::io::ErrorKind::NotFound {
            eprintln!("mare: remove sandbox temp {}: {error}", dir.display());
        }
        return;
    }
    // Another process may own a child: only remove an empty shared container.
    if let Some(base) = dir.parent()
        && let Err(error) = std::fs::remove_dir(base)
        && !matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty)
    {
        eprintln!("mare: remove sandbox temp container {}: {error}", base.display());
    }
}

#[cfg(test)]
mod cleanup_tests {
    use super::*;

    #[test]
    fn session_exit_callback_removes_private_directory_and_container() {
        const CHILD: &str = "MARE_TEST_SESSION_TEMP_EXIT";
        if std::env::var_os(CHILD).is_some() {
            let directory = session_temp_dir().unwrap();
            std::fs::write(directory.join("owned"), "cleanup at exit").unwrap();
            if std::env::var_os(CHILD).as_deref() == Some(std::ffi::OsStr::new("exit")) {
                crate::platform::exit(0);
            }
            return;
        }
        for exit_mode in ["return", "exit"] {
            let root = tempfile::tempdir().unwrap();
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "winsandbox::temp::cleanup_tests::session_exit_callback_removes_private_directory_and_container",
                    "--nocapture",
                ])
                .env(CHILD, exit_mode)
                .env("TMPDIR", root.path())
                .env("TEMP", root.path())
                .env("TMP", root.path())
                .output()
                .unwrap();
            assert!(result.status.success(), "child failed: {result:?}");
            assert!(
                std::fs::read_dir(root.path()).unwrap().next().is_none(),
                "exit callback left temp resources: {result:?}"
            );
            root.close().unwrap();
        }
    }

    #[test]
    fn session_temp_dir_recovers_when_temp_changes_and_previous_root_is_deleted() {
        const CHILD_PARENT: &str = "MARE_TEST_SESSION_TEMP_SWITCH_PARENT";
        if let Some(parent_raw) = std::env::var_os(CHILD_PARENT) {
            let parent = dunce_canonical(Path::new(&parent_raw)).unwrap();
            let root_a = parent.join("a");
            let root_b = parent.join("b");
            std::fs::create_dir_all(&root_a).unwrap();
            std::fs::create_dir_all(&root_b).unwrap();

            // Phase 1: create session temp under root_a, then delete root_a (simulating TestEnv drop).
            // SAFETY: this `--exact` child subprocess is single-threaded here.
            unsafe {
                for key in ["TMPDIR", "TEMP", "TMP"] {
                    std::env::set_var(key, &root_a);
                }
            }
            let dir_a = session_temp_dir().unwrap();
            assert!(dir_a.starts_with(&root_a), "{dir_a:?} not under {root_a:?}");
            assert_eq!(session_temp_dir().unwrap(), dir_a);
            std::fs::remove_dir_all(&root_a).unwrap();

            // Phase 2: switch TEMP to sibling root_b; must create a valid dir under root_b instead
            // of returning the deleted dir_a.
            // SAFETY: this `--exact` child subprocess is single-threaded here.
            unsafe {
                for key in ["TMPDIR", "TEMP", "TMP"] {
                    std::env::set_var(key, &root_b);
                }
            }
            let dir_b = session_temp_dir().unwrap();
            assert!(dir_b.starts_with(&root_b), "{dir_b:?} not under {root_b:?}");
            assert!(dir_b.is_dir(), "new session temp dir does not exist: {dir_b:?}");
            assert_ne!(dir_b, dir_a);
            assert_eq!(session_temp_grant(&[]), Ok(TempGrant::Isolated));

            // Phase 3: switch TEMP inside a workspace, verify TempGrant::Shared, then delete the
            // workspace before process exit so at_exit must ignore the already-deleted dir_ws.
            let ws = parent.join("ws");
            let ws_tmp = ws.join("tmp");
            std::fs::create_dir_all(&ws_tmp).unwrap();
            // SAFETY: this `--exact` child subprocess is single-threaded here.
            unsafe {
                for key in ["TMPDIR", "TEMP", "TMP"] {
                    std::env::set_var(key, &ws_tmp);
                }
            }
            let dir_ws = session_temp_dir().unwrap();
            assert!(dir_ws.starts_with(&ws_tmp), "{dir_ws:?} not under {ws_tmp:?}");
            assert_eq!(session_temp_grant(std::slice::from_ref(&ws)), Ok(TempGrant::Shared(ws.clone())));
            std::fs::remove_dir_all(&ws).unwrap();

            // Phase 4: switch back to root_b and confirm dir_b is reused cleanly; then delete
            // dir_b while TEMP still points to root_b and confirm a fresh dir is created.
            // SAFETY: this `--exact` child subprocess is single-threaded here.
            unsafe {
                for key in ["TMPDIR", "TEMP", "TMP"] {
                    std::env::set_var(key, &root_b);
                }
            }
            assert_eq!(session_temp_dir().unwrap(), dir_b);
            std::fs::remove_dir_all(&dir_b).unwrap();
            let dir_b2 = session_temp_dir().unwrap();
            assert!(dir_b2.starts_with(&root_b), "{dir_b2:?} not under {root_b:?}");
            assert!(dir_b2.is_dir());
            assert_ne!(dir_b2, dir_b);
            return;
        }

        let parent = tempfile::tempdir().unwrap();
        let parent_canon = dunce_canonical(parent.path()).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "winsandbox::temp::cleanup_tests::session_temp_dir_recovers_when_temp_changes_and_previous_root_is_deleted",
                "--nocapture",
            ])
            .env(CHILD_PARENT, &parent_canon)
            .env("TMPDIR", &parent_canon)
            .env("TEMP", &parent_canon)
            .env("TMP", &parent_canon)
            .output()
            .unwrap();
        assert!(result.status.success(), "child failed: {result:?}");
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            !stderr.contains("mare: remove sandbox temp"),
            "unexpected exit cleanup error for already-deleted test temp: {stderr}"
        );
        assert!(
            std::fs::read_dir(parent_canon.join("b")).unwrap().next().is_none(),
            "exit callback left temp resources in root_b: {result:?}"
        );
        parent.close().unwrap();
    }

    #[test]
    fn session_cleanup_preserves_other_owners_and_removes_empty_container() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("mare-sbx");
        let first = base.join("first");
        let second = base.join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("owned"), "keep").unwrap();
        remove_session_dir(&first);
        assert!(!first.exists());
        assert_eq!(std::fs::read_to_string(second.join("owned")).unwrap(), "keep");
        remove_session_dir(&second);
        assert!(!base.exists());
        temp.close().unwrap();
    }
}

pub(super) fn dunce_canonical(p: &Path) -> Result<PathBuf, String> {
    // the one path resolver (symlinks resolved per component, `\\?\` stripped)
    crate::realpath::resolve(p).map_err(|e| format!("cannot resolve sandbox path: {e}"))
}

/// `inner` is `outer` or inside it, by canonical identity (case, `\\?\` and 8.3 short names
/// don't count as differences; only real links and junctions do).
fn within(inner: &Path, outer: &Path) -> bool {
    let (Ok(ki), Ok(ko)) = (crate::realpath::canonical_path_key(inner), crate::realpath::canonical_path_key(outer))
    else {
        return false;
    };
    ki == ko || ki.starts_with(&format!("{}/", ko.trim_end_matches('/')))
}

/// The private temp directory and a writable root must not nest either way: ACE inheritance
/// would hand one's capability to the other.
pub fn disjoint(a: &Path, b: &Path) -> bool {
    crate::realpath::resolve(a).is_ok() && crate::realpath::resolve(b).is_ok() && !within(a, b) && !within(b, a)
}

/// What `/permission caps`, `mare doctor` and the sandbox report say when a writable root
/// contains %TEMP%.
pub const TEMP_NOT_ISOLATED: &str = "temp directory not separately isolated (a writable root contains %TEMP%: the \
     private temp directory uses that root's write access, not its own revocable grant)";

/// How the private temp directory gets its write access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TempGrant {
    /// its own revocable identity ([`temp_write_sid`]), disjoint from every writable root
    ///
    /// [`temp_write_sid`]: crate::winsandbox::temp_write_sid
    Isolated,
    /// this writable root contains %TEMP% (mare started in the home folder, at `C:\` or in
    /// %TEMP%): the private temp directory is already writable through the root's grant, so it
    /// gets no identity of its own
    Shared(PathBuf),
}

/// Decide [`TempGrant`] for writable `roots`, the shared temp directory `temp_base` (%TEMP%) and
/// the private one under it (`<temp_base>\mare-sbx\<pid>-<id>`). A root that contains
/// `temp_base` shares; any other overlap with the private directory (a root at `mare-sbx` or
/// inside the private directory) is refused as before.
pub fn temp_grant(roots: &[PathBuf], temp_base: &Path, private: &Path) -> Result<TempGrant, String> {
    for path in roots.iter().map(PathBuf::as_path).chain([temp_base, private]) {
        crate::realpath::resolve(path).map_err(|e| format!("cannot resolve sandbox path: {e}"))?;
    }
    if let Some(r) = roots.iter().find(|r| within(temp_base, r)) {
        return Ok(TempGrant::Shared(r.clone()));
    }
    if let Some(r) = roots.iter().find(|r| !disjoint(r, private)) {
        return Err(format!(
            "sandbox: the private temp directory {} and the writable root {} overlap (ACL inheritance \
             would merge their capabilities); set TEMP outside the workspace",
            private.display(),
            r.display()
        ));
    }
    Ok(TempGrant::Isolated)
}

/// [`temp_grant`] for this process's %TEMP% and private temp directory.
pub fn session_temp_grant(roots: &[PathBuf]) -> Result<TempGrant, String> {
    let private = session_temp_dir()?;
    temp_grant(roots, &dunce_canonical(&std::env::temp_dir())?, &private)
}
