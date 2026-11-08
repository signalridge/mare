//! `mare.fs`: read/write, stat, list, walk (gitignore-aware), glob.

use std::path::{Path, PathBuf};

use mlua::{Lua, MultiValue, Table, Value};

use mare_shared::lua::{nil_err, rt_err};

fn resolve(cwd: &Path, p: &str) -> PathBuf {
    let p = mare_shared::paths::expand(p);
    if p.is_absolute() { p } else { cwd.join(p) }
}

fn mtime(meta: &std::fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

struct WalkOpts {
    hidden: bool,
    gitignore: bool,
    max_depth: Option<usize>,
    limit: usize,
    glob: Option<globset::GlobSet>,
    dirs: bool,
}

fn walk(root: &Path, o: &WalkOpts) -> Vec<String> {
    let mut b = ignore::WalkBuilder::new(root);
    b.hidden(!o.hidden).git_ignore(o.gitignore).git_global(o.gitignore).git_exclude(o.gitignore).ignore(o.gitignore);
    b.max_depth(o.max_depth);
    b.filter_entry(|e| e.file_name() != ".git");
    let mut out = Vec::new();
    for e in b.build().flatten() {
        if e.depth() == 0 {
            continue;
        }
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_dir && !o.dirs {
            continue;
        }
        let rel = e.path().strip_prefix(root).unwrap_or(e.path());
        let rel_s = rel.to_string_lossy().into_owned();
        if let Some(g) = &o.glob
            && !g.is_match(rel)
        {
            continue;
        }
        out.push(if is_dir { format!("{rel_s}/") } else { rel_s });
        if out.len() >= o.limit {
            break;
        }
    }
    out
}

fn build_glob(patterns: &[String]) -> mlua::Result<globset::GlobSet> {
    let mut gb = globset::GlobSetBuilder::new();
    for p in patterns {
        let g = globset::GlobBuilder::new(p).literal_separator(false).build().map_err(rt_err)?;
        gb.add(g);
    }
    gb.build().map_err(rt_err)
}

fn write_file(path: &Path, data: &[u8], append: bool, atomic: bool, mode: Option<u32>) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let open = |p: &Path, append: bool| -> std::io::Result<std::fs::File> {
        let mut oo = std::fs::OpenOptions::new();
        oo.write(true).create(true);
        if append {
            oo.append(true);
        } else {
            oo.truncate(true);
        }
        #[cfg(unix)]
        if let Some(m) = mode {
            use std::os::unix::fs::OpenOptionsExt;
            oo.mode(m);
        }
        // Windows has no mode bits; files inherit the directory's ACL
        #[cfg(not(unix))]
        let _ = mode;
        oo.open(p)
    };
    if atomic && !append {
        let tmp = path.with_file_name(format!(
            ".{}.tmp-{}",
            path.file_name().and_then(|s| s.to_str()).unwrap_or("mare"),
            std::process::id()
        ));
        let mut f = open(&tmp, false)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        return mare_shared::paths::rename_retry(&tmp, path);
    }
    #[cfg(unix)]
    if let Some(m) = mode
        && path.exists()
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(m))?;
    }
    open(path, append)?.write_all(data)
}

pub fn install(lua: &Lua, mare: &Table, cwd: PathBuf) -> mlua::Result<()> {
    let t = lua.create_table()?;
    macro_rules! cwdc {
        () => {
            cwd.clone()
        };
    }

    let c = cwdc!();
    t.set("resolve", lua.create_function(move |_, p: String| Ok(resolve(&c, &p).to_string_lossy().into_owned()))?)?;
    // read / write / list run on the blocking pool (async): large files never stall the
    // single-threaded runtime. Call them from coroutines (all plugin code runs in one).
    // read(path) -> content | nil, err
    let c = cwdc!();
    t.set(
        "read",
        lua.create_async_function(move |lua, p: String| {
            let path = resolve(&c, &p);
            let denied = crate::exec_ctx::check(&lua, "read", &path.to_string_lossy());
            async move {
                denied?;
                match tokio::task::spawn_blocking(move || std::fs::read(path)).await.map_err(rt_err)? {
                    Ok(b) => Ok(MultiValue::from_vec(vec![Value::String(lua.create_string(&b)?)])),
                    Err(e) => nil_err(&lua, e),
                }
            }
        })?,
    )?;
    // write(path, data, {mode=0o600, append=false, atomic=false}) -> true | nil, err
    // (creates parent dirs; atomic = write a temp file, fsync, rename — for credentials etc.)
    let c = cwdc!();
    t.set(
        "write",
        lua.create_async_function(move |lua, (p, data, opts): (String, mlua::LuaString, Option<Table>)| {
            let path = resolve(&c, &p);
            let denied = crate::exec_ctx::check(&lua, "write", &path.to_string_lossy());
            let data = data.as_bytes().to_vec();
            let flag = |k: &str| opts.as_ref().and_then(|o| o.get::<Option<bool>>(k).ok().flatten()).unwrap_or(false);
            let (append, atomic) = (flag("append"), flag("atomic"));
            let mode = opts.as_ref().and_then(|o| o.get::<Option<u32>>("mode").ok().flatten());
            async move {
                denied?;
                let r = tokio::task::spawn_blocking(move || write_file(&path, &data, append, atomic, mode))
                    .await
                    .map_err(rt_err)?;
                match r {
                    Ok(()) => Ok(MultiValue::from_vec(vec![Value::Boolean(true)])),
                    Err(e) => nil_err(&lua, e),
                }
            }
        })?,
    )?;
    let c = cwdc!();
    t.set("exists", lua.create_function(move |_, p: String| Ok(resolve(&c, &p).exists()))?)?;
    // stat(path) -> {kind, size, mtime} | nil
    let c = cwdc!();
    t.set(
        "stat",
        lua.create_function(move |lua, p: String| {
            let Ok(m) = std::fs::metadata(resolve(&c, &p)) else { return Ok(None) };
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
            Ok(Some(t))
        })?,
    )?;
    let c = cwdc!();
    t.set(
        "mkdir",
        lua.create_function(move |lua, p: String| {
            let path = resolve(&c, &p);
            crate::exec_ctx::check(lua, "write", &path.to_string_lossy())?;
            std::fs::create_dir_all(path).map_err(rt_err)
        })?,
    )?;
    let c = cwdc!();
    t.set(
        "remove",
        lua.create_function(move |lua, (p, recursive): (String, Option<bool>)| {
            let path = resolve(&c, &p);
            crate::exec_ctx::check(lua, "write", &path.to_string_lossy())?;
            let r = if path.is_dir() {
                if recursive.unwrap_or(false) { std::fs::remove_dir_all(&path) } else { std::fs::remove_dir(&path) }
            } else {
                std::fs::remove_file(&path)
            };
            r.map_err(rt_err)
        })?,
    )?;
    let c = cwdc!();
    t.set(
        "rename",
        lua.create_function(move |lua, (a, b): (String, String)| {
            let (a, b) = (resolve(&c, &a), resolve(&c, &b));
            crate::exec_ctx::check_all(lua, "write", [&*a.to_string_lossy(), &*b.to_string_lossy()])?;
            std::fs::rename(a, b).map_err(rt_err)
        })?,
    )?;
    // list(dir) -> { {name, kind}, ... } sorted
    let c = cwdc!();
    t.set(
        "list",
        lua.create_async_function(move |lua, p: String| {
            let dir = resolve(&c, &p);
            let denied = crate::exec_ctx::check(&lua, "read", &dir.to_string_lossy());
            async move {
                denied?;
                let mut v: Vec<(String, bool)> = tokio::task::spawn_blocking(move || match std::fs::read_dir(dir) {
                    Ok(rd) => rd
                        .flatten()
                        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path().is_dir()))
                        .collect(),
                    Err(_) => vec![],
                })
                .await
                .map_err(rt_err)?;
                v.sort();
                let t = lua.create_table()?;
                for (i, (n, d)) in v.into_iter().enumerate() {
                    let e = lua.create_table()?;
                    e.set("name", n)?;
                    e.set("kind", if d { "dir" } else { "file" })?;
                    t.set(i + 1, e)?;
                }
                Ok(t)
            }
        })?,
    )?;
    // walk(dir, {hidden, gitignore=true, max_depth, limit=20000, glob, dirs}) -> relative paths
    let c = cwdc!();
    t.set(
        "walk",
        lua.create_async_function(move |lua, (p, opts): (Option<String>, Option<Table>)| {
            let root = resolve(&c, p.as_deref().unwrap_or("."));
            let denied = crate::exec_ctx::check(&lua, "read", &root.to_string_lossy());
            async move {
                denied?;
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
                tokio::task::spawn_blocking(move || walk(&root, &o)).await.map_err(rt_err)
            }
        })?,
    )?;
    t.set("cwd", cwd.to_string_lossy().into_owned())?;
    t.set("home", dirs::home_dir().map(|p| p.to_string_lossy().into_owned()))?;
    t.set("sep", std::path::MAIN_SEPARATOR.to_string())?;
    mare.set("fs", t)?;
    Ok(())
}
