//! `mare.workspace`: the session's workspace directories (default: cwd). `@` completion,
//! project trust and tool path hints use it; `/add-dir` and ACP `additionalDirectories` extend it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use mlua::{Lua, Table};

#[derive(Clone)]
struct WorkspaceState(Arc<RwLock<Vec<PathBuf>>>);

fn canon(p: &Path) -> PathBuf {
    dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Validate a single workspace directory candidate: must be an existing physical absolute directory
/// (no symlinks anywhere), and must not overlap host-protected or project-protected paths.
pub fn validate_single_dir(cwd: &Path, raw: &Path) -> Result<PathBuf, String> {
    let physical = crate::ossandbox::validate_root(raw)?;
    for entry in crate::ossandbox::protected::host_protected() {
        let hp = crate::realpath::resolve(&entry.path).map_err(|e| {
            format!(
                "{}: cannot resolve protected path {}: {e}",
                crate::ossandbox::SANDBOX_INVALID_ROOT,
                entry.path.display()
            )
        })?;
        if physical.starts_with(&hp) || hp.starts_with(&physical) {
            return Err(format!(
                "{}: additional workspace directory {} overlaps host-protected path {}",
                crate::ossandbox::SANDBOX_INVALID_ROOT,
                physical.display(),
                hp.display()
            ));
        }
    }
    for pp in crate::ossandbox::root_protected_subpaths(&canon(cwd)).map_err(|e| {
        format!(
            "{}: cannot resolve protected paths under {}: {e}",
            crate::ossandbox::SANDBOX_INVALID_ROOT,
            cwd.display()
        )
    })? {
        if physical.starts_with(&pp) {
            return Err(format!(
                "{}: additional workspace directory {} is inside protected path {}",
                crate::ossandbox::SANDBOX_INVALID_ROOT,
                physical.display(),
                pp.display()
            ));
        }
    }
    Ok(physical)
}

/// Validate ACP `additionalDirectories` upfront before starting a host: all entries must be valid
/// existing physical directories; deduplicates against `cwd` and repeated entries.
pub fn validate_additional_dirs(cwd: &Path, raw_dirs: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let cwd_canon = canon(cwd);
    let mut out = Vec::new();
    for raw in raw_dirs {
        let physical = validate_single_dir(cwd, raw)?;
        if physical != cwd_canon && !out.contains(&physical) {
            out.push(physical);
        }
    }
    Ok(out)
}

/// Validate one additional workspace directory against static rules AND the Lua VM's active
/// sandbox (`deny_read`, `protected_subpaths`, and inherited ceiling when `workspace-write`).
pub fn validate_workspace_root_in_lua(lua: &Lua, cwd: &Path, raw: &str) -> Result<PathBuf, String> {
    let physical = validate_single_dir(cwd, Path::new(raw))?;
    if let Some(policy) = crate::ossandbox::current(lua) {
        for denied in &policy.deny_read {
            if physical.starts_with(&denied.target) || denied.target.starts_with(&physical) {
                return Err(format!(
                    "{}: additional workspace directory {} conflicts with deny_read path {}",
                    crate::ossandbox::SANDBOX_INVALID_ROOT,
                    physical.display(),
                    denied.target.display()
                ));
            }
        }
        for pp in policy.protected_subpaths() {
            if physical.starts_with(&pp) {
                return Err(format!(
                    "{}: additional workspace directory {} is inside protected path {}",
                    crate::ossandbox::SANDBOX_INVALID_ROOT,
                    physical.display(),
                    pp.display()
                ));
            }
        }
        if policy.level == crate::ossandbox::Level::WorkspaceWrite
            && let Some(ceil) = crate::ossandbox::ceiling(lua)
        {
            let covered = match ceil.level {
                crate::ossandbox::Level::FullAccess => true,
                crate::ossandbox::Level::WorkspaceWrite => ceil.writable.iter().any(|w| physical.starts_with(w)),
                crate::ossandbox::Level::ReadOnly => false,
            };
            if !covered {
                return Err(format!(
                    "{}: additional workspace directory {} exceeds the inherited sandbox ceiling",
                    crate::ossandbox::SANDBOX_INVALID_ROOT,
                    physical.display()
                ));
            }
        }
    }
    Ok(physical)
}

fn dirs_checked(lua: &Lua) -> mlua::Result<Vec<PathBuf>> {
    let policy = crate::exec_ctx::active(lua)?.map(|a| a.policy);
    let Some(state) = lua.app_data_ref::<WorkspaceState>() else {
        return Ok(Vec::new());
    };
    Ok(state.0.read().unwrap().iter().filter(|p| policy.as_ref().is_none_or(|pcy| pcy.can_read(p))).cloned().collect())
}

/// Current readable workspace directories for this Lua VM (`[cwd, ...extras]`).
pub fn dirs(lua: &Lua) -> Vec<PathBuf> {
    dirs_checked(lua).unwrap_or_default()
}

/// Atomically replace the extra workspace directories while keeping `cwd` (`v[0]`) permanent.
pub fn replace(lua: &Lua, extra: Vec<PathBuf>) -> Vec<PathBuf> {
    if let Some(state) = lua.app_data_ref::<WorkspaceState>() {
        let mut v = state.0.write().unwrap();
        v.truncate(1);
        for p in extra {
            let p = canon(&p);
            if !v.contains(&p) {
                v.push(p);
            }
        }
    }
    dirs(lua)
}

pub fn install(lua: &Lua, mare: &Table, cwd: PathBuf) -> mlua::Result<()> {
    let dirs = Arc::new(RwLock::new(vec![canon(&cwd)]));
    lua.set_app_data(WorkspaceState(dirs.clone()));
    let resolve = {
        let cwd = cwd.clone();
        move |p: &str| -> PathBuf {
            let p = mare_shared::paths::expand(p);
            if p.is_absolute() { p } else { cwd.join(p) }
        }
    };
    let t = lua.create_table()?;
    t.set(
        "dirs",
        lua.create_function(|lua, ()| {
            Ok(dirs_checked(lua)?.into_iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>())
        })?,
    )?;
    let (d, r) = (dirs.clone(), resolve.clone());
    t.set(
        "add",
        lua.create_function(move |lua, p: String| {
            let p = r(&p);
            crate::exec_ctx::check(lua, "read", &p.to_string_lossy())?;
            let p = canon(&p);
            if !p.is_dir() {
                return Ok(false);
            }
            let mut v = d.write().unwrap();
            if !v.contains(&p) {
                v.push(p);
            }
            Ok(true)
        })?,
    )?;
    let (d, r) = (dirs.clone(), resolve.clone());
    t.set(
        "remove",
        lua.create_function(move |lua, p: String| {
            let p = r(&p);
            crate::exec_ctx::check(lua, "read", &p.to_string_lossy())?;
            let p = canon(&p);
            let mut v = d.write().unwrap();
            // the first entry (cwd) is permanent
            if v.first() != Some(&p) {
                v.retain(|x| x != &p);
            }
            Ok(())
        })?,
    )?;
    let (d, r) = (dirs, resolve);
    t.set(
        "contains",
        lua.create_function(move |lua, p: String| {
            let p = r(&p);
            crate::exec_ctx::check(lua, "read", &p.to_string_lossy())?;
            let p = canon(&p);
            Ok(d.read().unwrap().iter().any(|dir| p.starts_with(dir)))
        })?,
    )?;
    mare.set("workspace", t)?;
    Ok(())
}
