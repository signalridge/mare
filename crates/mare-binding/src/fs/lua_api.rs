//! Lua bindings installation for `mare.fs`.

use std::path::{Path, PathBuf};

use mlua::{Lua, MultiValue, Table, Value};

use mare_shared::lua::{reg, rt_err};

use super::dir::{WalkOpts, build_glob, walk};
use super::error::{FsFailure, FsResult};
#[cfg(not(any(test, debug_assertions)))]
use super::read::read_file_capped_typed;
use super::read::{
    MAX_SNIFF_BYTES, ReadOpenError, ReadWindowOpts, open_authorized_regular, read_window_file, sniff_kind,
};
use super::write::{Beneath, WriteOptions, anchored_mkdir_all, anchored_remove, anchored_rename, write_file_typed};
use super::{mtime, resolve};

pub fn install(lua: &Lua, mare: &Table, cwd: PathBuf) -> mlua::Result<()> {
    let t = lua.create_table()?;
    install_path_ops(lua, &t, &cwd)?;
    super::path_glob::install(lua, &t, &cwd)?;
    install_read_ops(lua, &t, &cwd)?;
    install_write_ops(lua, &t, &cwd)?;
    install_dir_ops(lua, &t, &cwd)?;
    t.set("cwd", cwd.to_string_lossy().into_owned())?;
    t.set("home", dirs::home_dir().map(|p| p.to_string_lossy().into_owned()))?;
    t.set("sep", std::path::MAIN_SEPARATOR.to_string())?;
    mare.set("fs", t)?;
    Ok(())
}

/// Strictly require a Lua string for filesystem path arguments (rejects numbers/booleans
/// instead of silently coercing integers such as `123` to `"123"`).
struct StrictPath(String);

impl mlua::FromLua for StrictPath {
    fn from_lua(value: Value, _lua: &Lua) -> mlua::Result<Self> {
        match value {
            Value::String(s) => Ok(Self(s.to_str()?.to_owned())),
            other => {
                Err(mlua::Error::FromLuaConversionError { from: other.type_name(), to: "string".into(), message: None })
            }
        }
    }
}

fn opt<T: mlua::FromLua>(opts: Option<&Table>, key: &str) -> mlua::Result<Option<T>> {
    Ok(opts.map(|o| o.get::<Option<T>>(key)).transpose()?.flatten())
}

fn opt_usize(opts: Option<&Table>, key: &str) -> mlua::Result<Option<usize>> {
    match opt::<i64>(opts, key)? {
        Some(n) if n < 0 => Err(rt_err(format!("{key} must be a non-negative integer"))),
        Some(n) => usize::try_from(n).map(Some).map_err(|_| rt_err(format!("{key} is too large"))),
        None => Ok(None),
    }
}

fn bool_opt(opts: Option<&Table>, key: &str) -> mlua::Result<bool> {
    Ok(opt::<bool>(opts, key)?.unwrap_or(false))
}

fn policy_cwd_opt(opts: Option<&Table>, fallback: &Path) -> mlua::Result<PathBuf> {
    Ok(opt::<String>(opts, "cwd")?.map(PathBuf::from).unwrap_or_else(|| fallback.to_path_buf()))
}

fn timestamp_ms(res: std::io::Result<std::time::SystemTime>) -> i64 {
    res.ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

pub(super) fn fs_failure_tuple(lua: &Lua, error: &FsFailure) -> mlua::Result<MultiValue> {
    Ok(MultiValue::from_vec(vec![
        Value::Nil,
        Value::String(lua.create_string(&error.message)?),
        Value::String(lua.create_string(error.kind.as_str())?),
    ]))
}

/// Detect whether the directory/volume hosting `existing_ancestor` resolves names
/// case-insensitively (`pathconf(_PC_CASE_SENSITIVE)` on macOS, `FileCaseSensitiveInfo`
/// on Windows, and WSL `/mnt/<drive>`, `FS_CASEFOLD_FL`, or case-insensitive filesystem magic
/// on Linux). Regular files, FIFOs, and other non-directory entries query their parent
/// directory and open non-blockingly (`O_NONBLOCK | O_NOFOLLOW` on Linux).
fn path_is_case_insensitive(existing_ancestor: &Path, physical: &Path) -> bool {
    let target = match std::fs::symlink_metadata(existing_ancestor) {
        Ok(m) if !m.is_dir() => existing_ancestor.parent().unwrap_or(existing_ancestor),
        _ => existing_ancestor,
    };
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let _ = physical;
        if let Ok(c_path) = CString::new(target.as_os_str().as_bytes()) {
            let v = unsafe { libc::pathconf(c_path.as_ptr(), libc::_PC_CASE_SENSITIVE) };
            return v == 0;
        }
        false
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_CASE_SENSITIVE_INFO, FILE_FLAG_BACKUP_SEMANTICS, FileCaseSensitiveInfo, GetFileInformationByHandleEx,
        };
        const FILE_CS_FLAG_CASE_SENSITIVE_DIR: u32 = 1;
        let _ = physical;
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
        if let Ok(file) = opts.open(target) {
            let mut info = FILE_CASE_SENSITIVE_INFO { Flags: 0 };
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    file.as_raw_handle() as _,
                    FileCaseSensitiveInfo,
                    (&mut info as *mut FILE_CASE_SENSITIVE_INFO).cast(),
                    std::mem::size_of::<FILE_CASE_SENSITIVE_INFO>() as u32,
                )
            };
            if ok != 0 {
                return (info.Flags & FILE_CS_FLAG_CASE_SENSITIVE_DIR) == 0;
            }
        }
        true
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        if mare_shared::paths::is_wsl_mount_path(physical) || mare_shared::paths::is_wsl_mount_path(target) {
            return true;
        }
        if let Ok(file) =
            std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(target)
        {
            // ext4 / f2fs per-directory casefold flag (`FS_IOC_GETFLAGS`, `FS_CASEFOLD_FL`).
            const FS_CASEFOLD_FL: libc::c_long = 0x4000_0000;
            let req = ((2usize << 30) | (std::mem::size_of::<libc::c_long>() << 16) | ((b'f' as usize) << 8) | 1)
                as libc::Ioctl;
            let mut flags: libc::c_long = 0;
            if unsafe { libc::ioctl(file.as_raw_fd(), req, &mut flags) } == 0 && (flags & FS_CASEFOLD_FL) != 0 {
                return true;
            }
            let mut st: libc::statfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) } == 0 {
                let ft = u64::from(st.f_type as u32);
                // FAT/vfat (0x4d44), exFAT (0x2011bab0), NTFS3 (0x5346544e), CIFS (0xff534d42), SMB2 (0xfe534d42)
                if matches!(ft, 0x4d44 | 0x2011_bab0 | 0x5346_544e | 0xff53_4d42 | 0xfe53_4d42) {
                    return true;
                }
            }
        }
        false
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = (target, physical);
        false
    }
}

fn exec_denied_message(error: &mlua::Error) -> Option<String> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<mare_shared::errors::Coded>())
        .filter(|coded| coded.code == "denied")
        .map(|coded| coded.message.clone())
}

fn resolve_and_check_read_effective(
    lua: &Lua,
    active: Option<&crate::exec_ctx::Active>,
    explicit: &[crate::ossandbox::Policy],
    path: &Path,
    policy_cwd: &Path,
) -> mlua::Result<FsResult<PathBuf>> {
    let mut refs = Vec::with_capacity(usize::from(active.is_some()) + explicit.len());
    if let Some(a) = active {
        refs.push(&a.policy);
    }
    refs.extend(explicit.iter());
    let effective_cwd = active.map_or(policy_cwd, |a| a.cwd.as_path());
    match crate::ossandbox::access::resolve_and_check_read_policies(&refs, path, effective_cwd) {
        Ok(resolved) => Ok(Ok(resolved.physical)),
        Err(crate::ossandbox::access::ReadPoliciesError::Denied { policy_index, denial, .. }) => {
            if let Some(a) = active
                && policy_index == 0
            {
                return Err(crate::exec_ctx::deny_observed(lua, a, &denial, "read"));
            }
            let explicit_idx = if active.is_some() { policy_index - 1 } else { policy_index };
            Ok(Err(FsFailure::denied(explicit[explicit_idx].denial_marker(&denial))))
        }
        Err(crate::ossandbox::access::ReadPoliciesError::Io(err)) => Ok(Err(FsFailure::from_io(err))),
    }
}

/// Resolve under the current execution policy, including host-protected paths and deny-read.
pub fn resolve_policy_path(lua: &Lua, path: &Path) -> mlua::Result<mare_shared::paths::ResolvedPath> {
    let active = crate::exec_ctx::active(lua)?;
    let policy = active.as_ref().map(|a| a.policy.clone()).or_else(|| crate::ossandbox::current(lua));
    let protected = policy.as_ref().map(|_| crate::ossandbox::access::ProtectedHostMatcher::load());
    let checked = mare_shared::paths::resolve_path_checked(path, |part| {
        if let Some(policy) = &policy {
            let denied = policy.deny_read.iter().any(|d| {
                d.is_dir.is_none()
                    || crate::realpath::path_within(part, &d.input)
                    || crate::realpath::path_within(part, &d.target)
            });
            let host_secret = protected.as_ref().is_some_and(|m| m.matches_part(part));
            if denied || host_secret {
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "path metadata is denied"));
            }
        }
        Ok(())
    })
    .map_err(rt_err)?;
    if let Some(active) = &active {
        for path in [&checked.logical, &checked.physical] {
            crate::exec_ctx::check_with(lua, active, "read", &path.to_string_lossy())?;
        }
    }
    Ok(checked)
}

fn install_path_ops(lua: &Lua, t: &Table, cwd: &Path) -> mlua::Result<()> {
    let c = cwd.to_path_buf();
    t.set(
        "resolve",
        reg::sync_fn(lua, "mare.fs.resolve", move |_, StrictPath(p): StrictPath| {
            Ok(resolve(&c, &p).to_string_lossy().into_owned())
        })?,
    )?;
    let c = cwd.to_path_buf();
    t.set(
        "project_root",
        reg::sync_fn(lua, "mare.fs.project_root", move |lua, ()| {
            let root = mare_shared::project::resource_root(&c).root.unwrap_or_else(|| c.clone());
            crate::exec_ctx::check(lua, "read", &root.to_string_lossy())?;
            Ok(root.to_string_lossy().into_owned())
        })?,
    )?;
    // relative(p) -> p without the cwd in front when it lies below it, else p as given (what
    // tool results and views show; Windows spellings of the cwd fold to one: relpath.rs)
    let base = cwd.to_string_lossy().into_owned();
    t.set(
        "relative",
        reg::sync_fn(lua, "mare.fs.relative", move |_, StrictPath(p): StrictPath| {
            Ok(crate::relpath::relative_to(&p, &base).unwrap_or(p))
        })?,
    )?;
    // realpath(path) -> physical path, appending only a verified missing suffix
    //
    let c = cwd.to_path_buf();
    t.set(
        "realpath",
        reg::sync_fn(lua, "mare.fs.realpath", move |lua, StrictPath(p): StrictPath| {
            let path = resolve(&c, &p);
            let resolved = resolve_policy_path(lua, &path)?;
            Ok(resolved.physical.to_string_lossy().into_owned())
        })?,
    )?;
    let c = cwd.to_path_buf();
    t.set(
        "resolve_path",
        reg::sync_fn(
            lua,
            "mare.fs.resolve_path",
            move |lua, (StrictPath(p), base): (StrictPath, Option<StrictPath>)| {
                if p.is_empty() || p.contains('\0') {
                    return Err(rt_err("invalid path"));
                }
                let base = base.map(|b| PathBuf::from(b.0)).unwrap_or_else(|| c.clone());
                if !base.is_absolute() {
                    return Err(rt_err("path base must be absolute"));
                }
                let p = resolve(&base, &p);
                let path = resolve_policy_path(lua, &p)?;
                let logical = path.logical.to_str().ok_or_else(|| rt_err("path is not valid UTF-8"))?;
                let physical = path.physical.to_str().ok_or_else(|| rt_err("path is not valid UTF-8"))?;
                let out = lua.create_table()?;
                out.set("logical", logical)?;
                out.set("physical", physical)?;
                let identity = mare_store::file_identity(&path.existing_ancestor)
                    .ok_or_else(|| rt_err("cannot determine path identity"))?;
                out.set("identity", identity)?;
                out.set("case_insensitive", path_is_case_insensitive(&path.existing_ancestor, &path.physical))?;
                Ok(out)
            },
        )?,
    )?;
    let c = cwd.to_path_buf();
    t.set(
        "exists",
        reg::sync_fn(lua, "mare.fs.exists", move |lua, StrictPath(p): StrictPath| {
            let path = resolve(&c, &p);
            crate::exec_ctx::check(lua, "read", &path.to_string_lossy())?;
            Ok(path.exists())
        })?,
    )?;
    let c = cwd.to_path_buf();
    t.set(
        "git_dir",
        reg::sync_fn(lua, "mare.fs.git_dir", move |lua, StrictPath(p): StrictPath| {
            let path = resolve(&c, &p);
            let mut denied = None;
            let found = mare_shared::git::marker_checked(&path, |p| {
                let Some(p) = p.to_str() else {
                    denied = Some(rt_err("sandbox: Git metadata path is not valid UTF-8"));
                    return false;
                };
                match crate::exec_ctx::check(lua, "read", p) {
                    Ok(()) => true,
                    Err(e) => {
                        denied = Some(e);
                        false
                    }
                }
            });
            if let Some(e) = denied {
                return Err(e);
            }
            // nil, "invalid gitfile": a `.git` file where Git's discovery stops (no repository)
            Ok(match found {
                mare_shared::git::Marker::Found(dir) => (Some(dir.to_string_lossy().into_owned()), None),
                mare_shared::git::Marker::Stop => (None, Some("invalid gitfile")),
                mare_shared::git::Marker::Skip => (None, None),
            })
        })?,
    )?;
    let c = cwd.to_path_buf();
    t.set(
        "git_branch",
        reg::sync_fn(lua, "mare.fs.git_branch", move |lua, p: Option<StrictPath>| {
            let path = match p {
                Some(StrictPath(p)) => resolve(&c, &p),
                None => c.clone(),
            };
            let active = crate::exec_ctx::active(lua)?;
            let denied = std::cell::RefCell::new(None);
            let branch = mare_shared::git::git_branch_checked_with_runner(
                &path,
                |p| {
                    if denied.borrow().is_some() {
                        return false;
                    }
                    let Some(p) = p.to_str() else {
                        *denied.borrow_mut() = Some(rt_err("sandbox: Git metadata path is not valid UTF-8"));
                        return false;
                    };
                    let res = match active.as_ref() {
                        Some(a) => crate::exec_ctx::check_with(lua, a, "read", p),
                        None => Ok(()),
                    };
                    match res {
                        Ok(()) => true,
                        Err(e) => {
                            *denied.borrow_mut() = Some(e);
                            false
                        }
                    }
                },
                |gitdir, args| {
                    if denied.borrow().is_some() {
                        return None;
                    }
                    let Some(a) = active.as_ref() else {
                        return mare_shared::git::run_git_head_query(gitdir, args);
                    };
                    let Some(gitdir_str) = gitdir.to_str() else {
                        *denied.borrow_mut() = Some(rt_err("sandbox: Git metadata path is not valid UTF-8"));
                        return None;
                    };
                    let spawn_cwd = if a.policy.restrict_read { gitdir } else { &a.cwd };
                    let prepared = match crate::ossandbox::Prepared::from_policy_with_approver(
                        a.policy.clone(),
                        spawn_cwd,
                        crate::netauth::approver(lua),
                    ) {
                        Ok(p) => p,
                        Err(e) => {
                            *denied.borrow_mut() = Some(e);
                            return None;
                        }
                    };
                    let git_prog = which::which("git")
                        .ok()
                        .and_then(|p| dunce::canonicalize(p).ok())
                        .filter(|p| a.policy.can_read(p))
                        .and_then(|p| p.into_os_string().into_string().ok())
                        .unwrap_or_else(|| "git".to_string());
                    let mut full_args =
                        vec!["--no-optional-locks".to_string(), "--git-dir".to_string(), gitdir_str.into()];
                    full_args.extend(args.iter().map(|s| (*s).to_string()));
                    let out = match crate::proc::run_sandboxed_output_sync(
                        &git_prog,
                        &full_args,
                        spawn_cwd,
                        mare_shared::git::GIT_ENV_OVERRIDES,
                        Some(&prepared),
                        Some(crate::trees::Owner::of(lua)),
                    ) {
                        Ok(out) => out,
                        Err(e) => {
                            *denied.borrow_mut() = Some(e);
                            return None;
                        }
                    };
                    if !out.status.success() {
                        let stderr = String::from_utf8_lossy(&out.stderr);
                        if let Some(reason) = prepared.start_failure(out.status.code(), &stderr) {
                            *denied.borrow_mut() = Some(rt_err(reason));
                            return None;
                        }
                        if let Some(denial) = prepared.classify(&stderr) {
                            *denied.borrow_mut() = Some(crate::exec_ctx::deny_observed(lua, a, &denial, "read"));
                            return None;
                        }
                        return None;
                    }
                    mare_shared::git::parse_git_head_output(&out)
                },
            );
            if let Some(e) = denied.into_inner() {
                return Err(e);
            }
            Ok(branch)
        })?,
    )?;
    // stat(path, {policies?, cwd?, strict?}?) -> {kind, size, mtime, ctime, ...} | nil[, err[, kind]]
    let c = cwd.to_path_buf();
    t.set(
        "stat",
        reg::sync_fn(lua, "mare.fs.stat", move |lua, (StrictPath(p), opts): (StrictPath, Option<Table>)| {
            let path = resolve(&c, &p);
            let strict = bool_opt(opts.as_ref(), "strict")?;
            let policy_cwd = policy_cwd_opt(opts.as_ref(), &c)?;
            let policies = super::read::resolve_policies(lua, opts.as_ref(), &policy_cwd)?;
            let active = crate::exec_ctx::active(lua)?;
            let physical = match resolve_and_check_read_effective(lua, active.as_ref(), &policies, &path, &policy_cwd) {
                Ok(Ok(p)) => p,
                Ok(Err(failure)) if strict => return fs_failure_tuple(lua, &failure.with_context("stat", &p)),
                Ok(Err(_)) => return Ok(MultiValue::from_vec(vec![Value::Nil])),
                Err(e) if strict => {
                    if let Some(msg) = exec_denied_message(&e) {
                        return fs_failure_tuple(lua, &FsFailure::denied(msg));
                    }
                    return Err(e);
                }
                Err(e) => return Err(e),
            };
            let target = physical;
            let m = match std::fs::metadata(&target) {
                Ok(m) => m,
                Err(e) if strict => return fs_failure_tuple(lua, &FsFailure::from(e).with_context("stat", &p)),
                Err(_) => return Ok(MultiValue::from_vec(vec![Value::Nil])),
            };
            let t = lua.create_table()?;
            t.set(
                "kind",
                if m.is_dir() {
                    "dir"
                } else if m.is_file() {
                    "file"
                } else {
                    "other"
                },
            )?;
            t.set("size", m.len())?;
            t.set("mtime", mtime(&m))?;
            t.set("ctime", timestamp_ms(m.created()))?;
            // Unix permission bits (e.g. credential files must not be group/other-readable)
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                t.set("mode", m.permissions().mode() & 0o7777)?;
                // hard links to this file (edits of a linked file write in place to keep them)
                t.set("nlink", std::os::unix::fs::MetadataExt::nlink(&m))?;
            }
            Ok(MultiValue::from_vec(vec![Value::Table(t)]))
        })?,
    )?;
    // identity(path) -> "dev:ino" (Windows "volume:index") | nil: one key per file however the path
    // is spelled
    let c = cwd.to_path_buf();
    t.set(
        "identity",
        reg::sync_fn(lua, "mare.fs.identity", move |lua, StrictPath(p): StrictPath| {
            let path = resolve(&c, &p);
            crate::exec_ctx::check(lua, "read", &path.to_string_lossy())?;
            Ok(mare_store::file_identity(&path))
        })?,
    )?;
    Ok(())
}

fn install_read_ops(lua: &Lua, t: &Table, cwd: &Path) -> mlua::Result<()> {
    // read / write / list run on the blocking pool (async): large files never stall the
    // single-threaded runtime. Call them from coroutines (all plugin code runs in one).
    // read(path, {max_bytes}?) -> content | nil, err. With max_bytes the size is checked first
    // and the read stops one byte past the cap, so a file that grows after the stat is still
    // refused; the error ends in "(too_large)".
    let c = cwd.to_path_buf();
    t.set(
        "read",
        reg::async_fn(lua, "mare.fs.read", move |lua, (StrictPath(p), opts): (StrictPath, Option<Table>)| {
            let sync_capture = crate::activity::in_sync_capture();
            let path = resolve(&c, &p);
            let active = crate::exec_ctx::active(&lua);
            let max = opt::<u64>(opts.as_ref(), "max_bytes");
            let no_follow = bool_opt(opts.as_ref(), "no_follow");
            let policy_cwd = policy_cwd_opt(opts.as_ref(), &c);
            let policies = policy_cwd.as_ref().ok().map(|cwd| super::read::resolve_policies(&lua, opts.as_ref(), cwd));
            let active_pair =
                active.as_ref().ok().and_then(|opt| opt.as_ref().map(|a| (a.policy.clone(), a.cwd.clone())));
            let physical = match (&active, &policy_cwd, &policies) {
                (Ok(active), Ok(pcwd), Some(Ok(pols))) => {
                    Some(resolve_and_check_read_effective(&lua, active.as_ref(), pols, &path, pcwd))
                }
                _ => None,
            };
            async move {
                if sync_capture {
                    return Err(mlua::Error::RuntimeError("attempt to yield across a C-call boundary".into()));
                }
                let active = active?;
                let max = max?;
                let no_follow = no_follow?;
                let policy_cwd = policy_cwd?;
                let policies = policies.expect("policy_cwd succeeded")?;
                let physical = match physical.expect("policy inputs succeeded")? {
                    Ok(p) => p,
                    Err(failure) => return fs_failure_tuple(&lua, &failure.with_context("read", &p)),
                };
                let shown = p.clone();
                #[cfg(any(test, debug_assertions))]
                let after_stat_hook = max.and_then(|_| super::read::testing::clone_lua_after_stat_hook(&lua));
                #[cfg(any(test, debug_assertions))]
                let before_open_hook = super::read::testing::clone_lua_before_open_hook(&lua);
                // the room for the NUL an external string appends is made here, off the Lua thread
                let r = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, ReadOpenError> {
                    let file = open_authorized_regular(
                        &path,
                        &physical,
                        no_follow,
                        active_pair.as_ref(),
                        &policies,
                        &policy_cwd,
                        &shown,
                        #[cfg(any(test, debug_assertions))]
                        before_open_hook,
                    )?;
                    #[cfg(any(test, debug_assertions))]
                    let mut b = super::read::read_file_capped_typed_with_hook(file, max, &shown, after_stat_hook)
                        .map_err(ReadOpenError::Failure)?;
                    #[cfg(not(any(test, debug_assertions)))]
                    let mut b = read_file_capped_typed(file, max, &shown).map_err(ReadOpenError::Failure)?;
                    b.reserve_exact(1);
                    Ok(b)
                })
                .await
                .map_err(rt_err)?;
                match r {
                    // handed to Lua as is (Lua 5.5 external string), never copied on the Lua
                    // thread: copying 128 MiB into fresh Lua memory stalled timers ~160 ms on
                    // Windows, where first-touch page faults are slow
                    Ok(b) => Ok(MultiValue::from_vec(vec![Value::String(lua.create_external_string(b)?)])),
                    Err(ReadOpenError::ActiveDenied(denial)) => {
                        let a = active.as_ref().expect("active policy present when ActiveDenied");
                        Err(crate::exec_ctx::deny_observed(&lua, a, &denial, "read"))
                    }
                    Err(ReadOpenError::Failure(failure)) => fs_failure_tuple(&lua, &failure.with_context("read", &p)),
                }
            }
        })?,
    )?;
    // read_window(path, {offset=1, limit, max_bytes?, max_output_bytes?, max_line_bytes?})
    // -> {lines, total, size, hash, truncated, truncated_lines} | nil, err, kind
    // — streams the file line by line: only the bounded window is kept, the whole content is
    // hashed (sha256 hex, same as mare.crypto.sha256) for the read-before-edit record; a line that
    // isn't UTF-8 is a refusal ending in "(not_text)".
    let c = cwd.to_path_buf();
    t.set(
        "read_window",
        reg::async_fn(lua, "mare.fs.read_window", move |lua, (StrictPath(p), opts): (StrictPath, Option<Table>)| {
            let path = resolve(&c, &p);
            let active = crate::exec_ctx::active(&lua);
            let get = |k: &str| opts.as_ref().and_then(|o| o.get::<Option<usize>>(k).ok().flatten());
            let (offset, limit) = (get("offset").unwrap_or(1).max(1), get("limit").unwrap_or(usize::MAX));
            let max_bytes = opt::<u64>(opts.as_ref(), "max_bytes");
            let max_output_bytes = opt_usize(opts.as_ref(), "max_output_bytes");
            let max_line_bytes = opt_usize(opts.as_ref(), "max_line_bytes");
            let policy_cwd = policy_cwd_opt(opts.as_ref(), &c);
            let policies = policy_cwd.as_ref().ok().map(|cwd| super::read::resolve_policies(&lua, opts.as_ref(), cwd));
            let active_pair =
                active.as_ref().ok().and_then(|opt| opt.as_ref().map(|a| (a.policy.clone(), a.cwd.clone())));
            let physical = match (&active, &policy_cwd, &policies) {
                (Ok(active), Ok(pcwd), Some(Ok(pols))) => {
                    Some(resolve_and_check_read_effective(&lua, active.as_ref(), pols, &path, pcwd))
                }
                _ => None,
            };
            async move {
                let active = active?;
                let max_bytes = max_bytes?;
                let max_output_bytes = max_output_bytes?;
                let max_line_bytes = max_line_bytes?;
                let policy_cwd = policy_cwd?;
                let policies = policies.expect("policy_cwd succeeded")?;
                let physical = match physical.expect("policy inputs succeeded")? {
                    Ok(p) => p,
                    Err(failure) => return fs_failure_tuple(&lua, &failure.with_context("read", &p)),
                };
                let shown = p.clone();
                #[cfg(any(test, debug_assertions))]
                let before_open_hook = super::read::testing::clone_lua_before_open_hook(&lua);
                let r = tokio::task::spawn_blocking(move || -> Result<super::read::ReadWindowResult, ReadOpenError> {
                    let file = open_authorized_regular(
                        &path,
                        &physical,
                        false,
                        active_pair.as_ref(),
                        &policies,
                        &policy_cwd,
                        &shown,
                        #[cfg(any(test, debug_assertions))]
                        before_open_hook,
                    )?;
                    read_window_file(
                        file,
                        ReadWindowOpts { offset, limit, max_bytes, max_output_bytes, max_line_bytes },
                        &shown,
                    )
                    .map_err(ReadOpenError::Failure)
                })
                .await
                .map_err(rt_err)?;
                match r {
                    Ok(res) => {
                        let t = lua.create_table()?;
                        t.set("lines", res.lines)?;
                        t.set("total", res.total)?;
                        t.set("size", res.size)?;
                        t.set("hash", res.hash)?;
                        t.set("truncated", res.truncated)?;
                        t.set("truncated_lines", res.truncated_lines)?;
                        Ok(MultiValue::from_vec(vec![Value::Table(t)]))
                    }
                    Err(ReadOpenError::ActiveDenied(denial)) => {
                        let a = active.as_ref().expect("active policy present when ActiveDenied");
                        Err(crate::exec_ctx::deny_observed(&lua, a, &denial, "read"))
                    }
                    Err(ReadOpenError::Failure(failure)) => fs_failure_tuple(&lua, &failure.with_context("read", &p)),
                }
            }
        })?,
    )?;
    // sniff(path) -> {binary, kind, size}: a look at the first 8 KiB only (rejects binary files
    // with their type and size; never loads a large binary to find out)
    let c = cwd.to_path_buf();
    t.set(
        "sniff",
        reg::async_fn(lua, "mare.fs.sniff", move |lua, StrictPath(p): StrictPath| {
            let path = resolve(&c, &p);
            let active = crate::exec_ctx::active(&lua);
            let active_pair =
                active.as_ref().ok().and_then(|opt| opt.as_ref().map(|a| (a.policy.clone(), a.cwd.clone())));
            let physical =
                active.as_ref().ok().map(|a| resolve_and_check_read_effective(&lua, a.as_ref(), &[], &path, &c));
            let policy_cwd = c.clone();
            async move {
                let active = active?;
                let physical = physical.expect("active succeeded")?.map_err(|f| rt_err(f.with_context("read", &p)))?;
                let shown = p.clone();
                #[cfg(any(test, debug_assertions))]
                let before_open_hook = super::read::testing::clone_lua_before_open_hook(&lua);
                let (head, size) =
                    match tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, u64), ReadOpenError> {
                        use std::io::Read;
                        let mut f = open_authorized_regular(
                            &path,
                            &physical,
                            false,
                            active_pair.as_ref(),
                            &[],
                            &policy_cwd,
                            &shown,
                            #[cfg(any(test, debug_assertions))]
                            before_open_hook,
                        )?;
                        let size = f.metadata().map_err(|e| ReadOpenError::Failure(FsFailure::from_io(e)))?.len();
                        let mut buf = vec![0u8; MAX_SNIFF_BYTES];
                        let n = f.read(&mut buf).map_err(|e| ReadOpenError::Failure(FsFailure::from_io(e)))?;
                        buf.truncate(n);
                        Ok((buf, size))
                    })
                    .await
                    .map_err(rt_err)?
                    {
                        Ok(v) => v,
                        Err(ReadOpenError::ActiveDenied(denial)) => {
                            let a = active.as_ref().expect("active policy present when ActiveDenied");
                            return Err(crate::exec_ctx::deny_observed(&lua, a, &denial, "read"));
                        }
                        Err(ReadOpenError::Failure(failure)) => {
                            return Err(rt_err(failure.with_context("read", &p)));
                        }
                    };
                let kind = sniff_kind(&head);
                let binary = kind.is_some() || head.contains(&0);
                let t = lua.create_table()?;
                t.set("binary", binary)?;
                t.set("kind", kind.unwrap_or(if binary { "binary data" } else { "text" }))?;
                t.set("size", size)?;
                Ok(t)
            }
        })?,
    )?;
    Ok(())
}

#[cfg(all(test, unix))]
type ControlledWriteHook = Box<dyn Fn(&Path) -> std::io::Result<()>>;

#[cfg(all(test, unix))]
struct BeforeControlledWrite(ControlledWriteHook);

/// Test seam (unit tests only): runs after `exec_ctx::check` and before `spawn_blocking` writes.
#[cfg(all(test, unix))]
pub(super) fn before_controlled_write(lua: &Lua, callback: impl Fn(&Path) -> std::io::Result<()> + 'static) {
    lua.set_app_data(BeforeControlledWrite(Box::new(callback)));
}

fn install_write_ops(lua: &Lua, t: &Table, cwd: &Path) -> mlua::Result<()> {
    // write(path, data, {mode=0o600, append=false, atomic=false, create_new=false}) -> true | nil, err
    // (creates parent dirs; atomic = write a temp file, fsync, rename — for credentials etc.)
    let c = cwd.to_path_buf();
    t.set(
        "write",
        reg::async_fn(
            lua,
            "mare.fs.write",
            move |lua, (StrictPath(p), data, opts): (StrictPath, mlua::LuaString, Option<Table>)| {
                let path = resolve(&c, &p);
                let denied = crate::exec_ctx::check(&lua, "write", &path.to_string_lossy());
                let data = data.as_bytes().to_vec();
                let append = bool_opt(opts.as_ref(), "append");
                let atomic = bool_opt(opts.as_ref(), "atomic");
                let create_new = bool_opt(opts.as_ref(), "create_new");
                let capture_snapshot = bool_opt(opts.as_ref(), "capture_snapshot");
                let mode = opt::<u32>(opts.as_ref(), "mode");
                let sync_boundary = opt::<String>(opts.as_ref(), "sync_boundary").map(|b| b.map(|p| resolve(&c, &p)));
                let boundary_denied = sync_boundary
                    .as_ref()
                    .ok()
                    .and_then(|boundary| boundary.as_ref())
                    .map(|boundary| crate::exec_ctx::check(&lua, "write", &boundary.to_string_lossy()))
                    .transpose();
                // the policy the check was made against: preserved in full into the blocking write so
                // protected subpaths (`.git`, `.mare`, `deny_read`) are re-checked after opening the
                // parent directory handle
                let explicit_root = opt::<String>(opts.as_ref(), "root").map(|r| r.map(|p| resolve(&c, &p)));
                let policy_cwd = policy_cwd_opt(opts.as_ref(), &c);
                let extra_policies =
                    policy_cwd.as_ref().ok().map(|cwd| super::read::resolve_policies(&lua, opts.as_ref(), cwd));
                let exec_policy = crate::exec_ctx::active(&lua).ok().flatten().map(|a| a.policy);
                // Capture the original for tool calls and explicitly requested host/RPC writes.
                // A real tool call id takes precedence over the RPC fallback.
                let fallback = capture_snapshot.as_ref().copied().unwrap_or(false).then_some("rpc.fs.write");
                let snap = crate::snapshot::capture_context(&lua, fallback);
                async move {
                    denied?;
                    let (append, atomic, create_new) = (append?, atomic?, create_new?);
                    capture_snapshot?;
                    let mode = mode?;
                    let sync_boundary = sync_boundary?;
                    boundary_denied?;
                    let explicit_root = explicit_root?;
                    let policy_cwd = policy_cwd?;
                    let extra_policies = extra_policies.expect("policy_cwd succeeded")?;
                    let extra_check = super::read::check_policies_op(&extra_policies, "write", &path, &policy_cwd);
                    let active_policy = match exec_policy {
                        Some(pol) => Some(extra_policies.into_iter().fold(pol, |a, b| a.intersect(&b))),
                        None => extra_policies.into_iter().reduce(|a, b| a.intersect(&b)),
                    };
                    #[cfg(all(test, unix))]
                    if let Some(hook) = lua.app_data_ref::<BeforeControlledWrite>() {
                        (hook.0)(&path).map_err(rt_err)?;
                    }
                    let (beneath, anchored_root): (Beneath, Option<PathBuf>) = match (&active_policy, explicit_root) {
                        (Some(pol), _) => (Some(pol.writable.clone()), None),
                        (None, Some(root)) => (None, Some(root)),
                        (None, None) => (None, None),
                    };
                    let r = tokio::task::spawn_blocking(move || {
                        extra_check?;
                        if let Some(s) = &snap {
                            s.capture(&path);
                        }
                        let r = write_file_typed(
                            &path,
                            &data,
                            WriteOptions {
                                append,
                                atomic,
                                create_new,
                                mode,
                                sync_boundary: sync_boundary.as_deref(),
                                anchored_root: anchored_root.as_deref(),
                                policy: active_policy.as_ref(),
                            },
                            &beneath,
                        );
                        if r.is_ok()
                            && let Some(s) = &snap
                        {
                            s.after(&path);
                        }
                        r
                    })
                    .await
                    .map_err(rt_err)?;
                    match r {
                        Ok(()) => Ok(MultiValue::from_vec(vec![Value::Boolean(true)])),
                        Err(failure) => fs_failure_tuple(&lua, &failure.with_context("write", &p)),
                    }
                }
            },
        )?,
    )?;
    let c = cwd.to_path_buf();
    t.set(
        "mkdir",
        reg::sync_fn(lua, "mare.fs.mkdir", move |lua, StrictPath(p): StrictPath| {
            let path = resolve(&c, &p);
            crate::exec_ctx::check(lua, "write", &path.to_string_lossy())?;
            let policy = crate::exec_ctx::active(lua)?.map(|a| a.policy);
            anchored_mkdir_all(&path, policy.as_ref())
                .map_err(|e| rt_err(FsFailure::from(e).with_context("create directory", &p)))
        })?,
    )?;
    let c = cwd.to_path_buf();
    t.set(
        "remove",
        // async: removing a large tree must not block the Lua thread
        reg::async_fn(lua, "mare.fs.remove", move |lua, (StrictPath(p), recursive): (StrictPath, Option<bool>)| {
            let path = resolve(&c, &p);
            let checked = crate::exec_ctx::check(&lua, "write", &path.to_string_lossy());
            let policy = crate::exec_ctx::active(&lua).map(|a| a.map(|x| x.policy));
            let snap = crate::snapshot::capture_context(&lua, None);
            async move {
                checked?;
                let policy = policy?;
                tokio::task::spawn_blocking(move || {
                    let mut captured = false;
                    if let Some(s) = &snap
                        && std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
                    {
                        s.capture(&path);
                        captured = true;
                    }
                    let r = anchored_remove(&path, recursive.unwrap_or(false), policy.as_ref());
                    // a successful delete is a completed write: record that the path is gone
                    if r.is_ok()
                        && captured
                        && let Some(s) = &snap
                    {
                        s.after(&path);
                    }
                    r
                })
                .await
                .map_err(rt_err)?
                .map_err(|e| rt_err(FsFailure::from(e).with_context("remove", &p)))
            }
        })?,
    )?;
    let c = cwd.to_path_buf();
    let is_yieldable_fn: mlua::Function = lua.globals().get::<Table>("coroutine")?.get("isyieldable")?;
    t.set(
        "rename",
        reg::async_fn(
            lua,
            "mare.fs.rename",
            move |lua, (StrictPath(a_raw), StrictPath(b_raw)): (StrictPath, StrictPath)| {
                let (a, b) = (resolve(&c, &a_raw), resolve(&c, &b_raw));
                // Moving an unreadable file to a readable location would expose its contents;
                // snapshot capture also reads both paths before the rename.
                let allowed = crate::exec_ctx::check_all(&lua, "read", [&*a.to_string_lossy(), &*b.to_string_lossy()])
                    .and_then(|()| {
                        crate::exec_ctx::check_all(&lua, "write", [&*a.to_string_lossy(), &*b.to_string_lossy()])
                    })
                    .and_then(|()| Ok(crate::exec_ctx::active(&lua)?.map(|x| x.policy)));
                let snap = crate::snapshot::capture_context(&lua, None);
                let yieldable =
                    !crate::activity::in_sync_capture() && is_yieldable_fn.call::<bool>(()).unwrap_or(false);
                async move {
                    let policy = allowed?;
                    let do_rename = move || -> std::io::Result<()> {
                        if let Some(s) = &snap {
                            s.capture(&a);
                            s.capture(&b);
                        }
                        anchored_rename(&a, &b, policy.as_ref())?;
                        if let Some(s) = &snap {
                            s.after(&a);
                            s.after(&b);
                        }
                        Ok(())
                    };
                    if yieldable {
                        tokio::task::spawn_blocking(do_rename)
                            .await
                            .map_err(rt_err)?
                            .map_err(|e| rt_err(FsFailure::from(e).with_context("rename", &a_raw)))
                    } else {
                        match tokio::runtime::Handle::try_current() {
                            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                                tokio::task::block_in_place(do_rename)
                            }
                            _ => do_rename(),
                        }
                        .map_err(|e| rt_err(FsFailure::from(e).with_context("rename", &a_raw)))
                    }
                }
            },
        )?,
    )?;
    Ok(())
}

fn install_dir_ops(lua: &Lua, t: &Table, cwd: &Path) -> mlua::Result<()> {
    // list(dir, {strict=false}) -> { {name, kind}, ... } sorted | nil, err (when strict)
    let c = cwd.to_path_buf();
    t.set(
        "list",
        reg::async_fn(lua, "mare.fs.list", move |lua, (StrictPath(p), opts): (StrictPath, Option<Table>)| {
            let dir = resolve(&c, &p);
            let active = crate::exec_ctx::active(&lua);
            let strict = bool_opt(opts.as_ref(), "strict");
            let no_follow = bool_opt(opts.as_ref(), "no_follow");
            let filter_denied = bool_opt(opts.as_ref(), "filter_denied");
            let max_entries = opt::<usize>(opts.as_ref(), "max_entries");
            let policy_cwd = policy_cwd_opt(opts.as_ref(), &c);
            let extra_policies =
                policy_cwd.as_ref().ok().map(|cwd| super::read::resolve_policies(&lua, opts.as_ref(), cwd));
            let physical = match (&active, &policy_cwd, &extra_policies) {
                (Ok(active), Ok(pcwd), Some(Ok(pols))) => {
                    Some(resolve_and_check_read_effective(&lua, active.as_ref(), pols, &dir, pcwd))
                }
                _ => None,
            };
            async move {
                let policy_cwd = policy_cwd?;
                let mut policies = extra_policies.expect("policy_cwd succeeded")?;
                let active = active?;
                let strict = strict?;
                let no_follow = no_follow?;
                let filter_denied = filter_denied?;
                let max_entries = max_entries?;
                let physical = match physical.expect("policy inputs succeeded")? {
                    Ok(p) => p,
                    Err(failure) => {
                        return if strict {
                            fs_failure_tuple(&lua, &failure.with_context("list", &p))
                        } else {
                            Ok(MultiValue::from_vec(vec![Value::Table(lua.create_table()?)]))
                        };
                    }
                };
                if let Some(a) = active {
                    policies.push(a.policy);
                }
                let r = tokio::task::spawn_blocking(move || {
                    super::dir::list_dir_entries_checked(
                        &dir,
                        Some(&physical),
                        &policies,
                        &policy_cwd,
                        super::dir::ListDirOpts { strict, no_follow, filter_denied, max_entries },
                    )
                })
                .await
                .map_err(rt_err)?;
                match r {
                    Ok((mut v, truncated)) => {
                        v.sort();
                        let t = lua.create_table()?;
                        for (i, (n, kind)) in v.into_iter().enumerate() {
                            let e = lua.create_table()?;
                            e.set("name", n)?;
                            e.set("kind", kind.as_str())?;
                            t.set(i + 1, e)?;
                        }
                        if truncated {
                            t.set("truncated", true)?;
                        }
                        Ok(MultiValue::from_vec(vec![Value::Table(t)]))
                    }
                    Err(failure) => fs_failure_tuple(&lua, &failure.with_context("list", &p)),
                }
            }
        })?,
    )?;
    // walk(dir, {hidden, gitignore=true, max_depth, limit=20000, glob, dirs}) -> relative paths
    let c = cwd.to_path_buf();
    t.set(
        "walk",
        reg::async_fn(lua, "mare.fs.walk", move |lua, (p, opts): (Option<StrictPath>, Option<Table>)| {
            let root = resolve(&c, p.as_ref().map_or(".", |s| s.0.as_str()));
            let denied = crate::exec_ctx::check(&lua, "read", &root.to_string_lossy());
            let recursive = crate::exec_ctx::refuse_deny_read(&lua, "mare.fs.walk");
            let policy = crate::exec_ctx::active(&lua);
            async move {
                denied?;
                recursive?;
                let policy = policy?.map(|a| a.policy);
                let get_b =
                    |k: &str, d: bool| opts.as_ref().and_then(|o| o.get::<Option<bool>>(k).ok().flatten()).unwrap_or(d);
                let globs: Option<Vec<String>> = match opts.as_ref().map(|o| o.get::<Value>("glob")).transpose()? {
                    Some(Value::String(s)) => Some(vec![s.to_str()?.to_string()]),
                    Some(Value::Table(t)) => Some(t.sequence_values::<String>().collect::<mlua::Result<_>>()?),
                    _ => None,
                };
                let o = WalkOpts {
                    hidden: get_b("hidden", false),
                    gitignore: get_b("gitignore", true),
                    dirs: get_b("dirs", false),
                    max_depth: opts.as_ref().and_then(|o| o.get::<Option<usize>>("max_depth").ok().flatten()),
                    limit: opts.as_ref().and_then(|o| o.get::<Option<usize>>("limit").ok().flatten()).unwrap_or(20000),
                    glob: globs.map(|g| build_glob(&g)).transpose()?,
                };
                tokio::task::spawn_blocking(move || walk(&root, &o, policy.as_ref())).await.map_err(rt_err)
            }
        })?,
    )?;
    // index(dir, {hidden, gitignore=true, dirs, limit=50000}) -> an incrementally refreshed file
    // list (`@` completion; crate::fileindex): idx:refresh{min_interval_ms} -> generation,
    // idx:files() -> relative paths
    let c = cwd.to_path_buf();
    t.set(
        "index",
        reg::sync_fn(lua, "mare.fs.index", move |lua, (p, opts): (Option<StrictPath>, Option<Table>)| {
            let root = resolve(&c, p.as_ref().map_or(".", |s| s.0.as_str()));
            crate::exec_ctx::check(lua, "read", &root.to_string_lossy())?;
            crate::exec_ctx::refuse_deny_read(lua, "mare.fs.index")?;
            let get_b =
                |k: &str, d: bool| opts.as_ref().and_then(|o| o.get::<Option<bool>>(k).ok().flatten()).unwrap_or(d);
            let o = crate::fileindex::Opts {
                hidden: get_b("hidden", false),
                gitignore: get_b("gitignore", true),
                dirs: get_b("dirs", false),
                limit: opts.as_ref().and_then(|o| o.get::<Option<usize>>("limit").ok().flatten()).unwrap_or(50000),
            };
            Ok(crate::fileindex::create(lua, root, o))
        })?,
    )?;
    let c = cwd.to_path_buf();
    t.set(
        "watch",
        reg::async_fn(lua, "mare.fs.watch", move |lua, (StrictPath(p), on_change): (StrictPath, mlua::Function)| {
            let cwd = c.clone();
            async move { super::watch::start_watch(&lua, &cwd, &p, on_change).await }
        })?,
    )?;
    Ok(())
}
