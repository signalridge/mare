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

fn project_protected_paths(cwd: &Path) -> Vec<PathBuf> {
    let cwd_canon = canon(cwd);
    let mut out = vec![cwd_canon.join(".mare")];
    let git = cwd_canon.join(".git");
    if mare_shared::git::marker_present(&cwd_canon) {
        if git.is_file()
            && let Some(gitdir) = crate::ossandbox::gitdir_from_file(&git)
        {
            out.push(canon(&gitdir));
        }
        out.push(canon(&git));
    } else {
        out.push(git);
    }
    let rr = mare_shared::project::resource_root(&cwd_canon);
    if let Some(mare_dir) = rr.mare_dir() {
        out.push(canon(&mare_dir));
    }
    if let Some(proj_root) = rr.root {
        let mcp = proj_root.join(".mcp.json");
        if std::fs::symlink_metadata(&mcp).is_ok() {
            out.push(canon(&mcp));
        }
    }
    out
}

/// Validate a single workspace directory candidate: must be an existing physical absolute directory
/// (no symlinks anywhere), and must not overlap host-protected or project-protected paths.
pub fn validate_single_dir(cwd: &Path, raw: &Path) -> Result<PathBuf, String> {
    let physical = crate::ossandbox::validate_root(raw)?;
    for entry in crate::ossandbox::protected::host_protected() {
        let hp = crate::realpath::resolve(&entry.path);
        if physical.starts_with(&hp) || hp.starts_with(&physical) {
            return Err(format!(
                "{}: additional workspace directory {} overlaps host-protected path {}",
                crate::ossandbox::SANDBOX_INVALID_ROOT,
                physical.display(),
                hp.display()
            ));
        }
    }
    for pp in project_protected_paths(cwd) {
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

/// Current readable workspace directories for this Lua VM (`[cwd, ...extras]`).
pub fn dirs(lua: &Lua) -> Vec<PathBuf> {
    let policy = crate::exec_ctx::active(lua).ok().flatten().map(|a| a.policy);
    let Some(state) = lua.app_data_ref::<WorkspaceState>() else {
        return Vec::new();
    };
    state.0.read().unwrap().iter().filter(|p| policy.as_ref().is_none_or(|pcy| pcy.can_read(p))).cloned().collect()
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
    let d = dirs.clone();
    t.set(
        "dirs",
        lua.create_function(move |lua, ()| {
            let policy = crate::exec_ctx::active(lua)?.map(|a| a.policy);
            Ok(d.read()
                .unwrap()
                .iter()
                .filter(|p| policy.as_ref().is_none_or(|pcy| pcy.can_read(p)))
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>())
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
