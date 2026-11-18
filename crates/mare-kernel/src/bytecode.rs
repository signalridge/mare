//! The Lua bytecode cache (Neovim `vim.loader` style) behind plugin and module loading, and its
//! maintenance (`mare.loader.reset` / `prune`).

use std::path::PathBuf;

use mlua::Lua;

/// Compile a Lua file through the bytecode cache (Neovim `vim.loader` style): entries live in
/// ~/.cache/mare/luac keyed by path and are valid for the same mtime + size + mare version.
pub fn compile_cached(lua: &Lua, path: &std::path::Path, chunk_name: &str) -> anyhow::Result<Vec<u8>> {
    mare_shared::exec_ctx::check_process_path(lua, "read", &path.to_string_lossy())?;
    if mare_shared::exec_ctx::current(lua).is_some() {
        // The cache is host-owned and may be outside the tool's policy. Do not inspect or
        // modify it on a tool's behalf; compile the already-checked source directly.
        let src = std::fs::read_to_string(path)?;
        let f = lua.load(&src).set_mode(mlua::chunk::ChunkMode::Text).set_name(chunk_name).into_function()?;
        return Ok(f.dump(false));
    }
    let meta = std::fs::metadata(path)?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    let stamp = format!(
        "mare-luac {} {} {} {}\n",
        env!("CARGO_PKG_VERSION"),
        mtime.map(|d| d.as_nanos()).unwrap_or(0),
        meta.len(),
        path.to_string_lossy()
    );
    let cache = luac_dir().join(format!("{:016x}.luac", fnv(path.to_string_lossy().as_bytes())));
    if let Ok(data) = std::fs::read(&cache)
        && data.starts_with(stamp.as_bytes())
    {
        return Ok(data[stamp.len()..].to_vec());
    }
    let src = std::fs::read_to_string(path)?;
    let f = lua
        .load(&src)
        .set_mode(mlua::chunk::ChunkMode::Text)
        .set_name(chunk_name)
        .into_function()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let code = f.dump(false);
    if let Some(d) = cache.parent() {
        let _ = std::fs::create_dir_all(d);
        let mut out = stamp.into_bytes();
        out.extend_from_slice(&code);
        let _ = mare_shared::paths::write_atomic(&cache, &out, mare_shared::paths::WriteMode::Private);
    }
    Ok(code)
}

fn luac_dir() -> PathBuf {
    mare_shared::paths::cache_dir().join("luac")
}

/// `mare.loader.reset([path])` (Neovim `vim.loader.reset`): drop the bytecode cache, or the
/// entry of one source file. Returns how many entries were removed.
pub fn loader_reset(path: Option<&std::path::Path>) -> usize {
    let dir = luac_dir();
    if let Some(p) = path {
        let f = dir.join(format!("{:016x}.luac", fnv(p.to_string_lossy().as_bytes())));
        return usize::from(std::fs::remove_file(f).is_ok());
    }
    let mut n = 0;
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        if e.path().extension().is_some_and(|x| x == "luac") && std::fs::remove_file(e.path()).is_ok() {
            n += 1;
        }
    }
    n
}

/// Drop cache entries that can't be used again: another mare version, or a source file that is
/// gone or changed (Neovim `vim.loader` keeps its cache from growing the same way). Returns how
/// many were removed.
pub fn loader_prune() -> usize {
    loader_prune_at(&luac_dir())
}

fn loader_prune_at(directory: &std::path::Path) -> usize {
    use std::io::BufRead;
    let mut n = 0;
    for e in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "luac") {
            // a temporary file of an interrupted write — only an old one: a fresh temp file is
            // a write in progress (this process at startup, or another mare), and removing it
            // makes that write's rename fail
            let stale = || {
                e.metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > std::time::Duration::from_secs(600))
            };
            if p.extension().is_some_and(|x| x.to_string_lossy().starts_with("tmp"))
                && stale()
                && std::fs::remove_file(&p).is_ok()
            {
                n += 1;
            }
            continue;
        }
        let mut line = String::new();
        let ok =
            std::fs::File::open(&p).ok().and_then(|f| std::io::BufReader::new(f).read_line(&mut line).ok()).is_some();
        let fresh = ok && {
            let mut it = line.trim_end_matches('\n').splitn(5, ' ');
            let (magic, ver, mtime, len, src) = (it.next(), it.next(), it.next(), it.next(), it.next());
            magic == Some("mare-luac")
                && ver == Some(env!("CARGO_PKG_VERSION"))
                && src.is_some_and(|src| {
                    std::fs::metadata(src).is_ok_and(|m| {
                        let mt = m
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_nanos())
                            .unwrap_or(0);
                        Some(mt.to_string().as_str()) == mtime && Some(m.len().to_string().as_str()) == len
                    })
                })
        };
        if !fresh && std::fs::remove_file(&p).is_ok() {
            n += 1;
        }
    }
    n
}

/// [`loader_prune`] at most once a day (a `.pruned` stamp in the cache directory).
pub fn loader_prune_if_due() -> usize {
    loader_prune_if_due_at(&luac_dir())
}

/// Prune a cache directory captured by the host before submitting background work.
pub fn loader_prune_if_due_at(directory: &std::path::Path) -> usize {
    let stamp = directory.join(".pruned");
    let due = std::fs::metadata(&stamp)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_none_or(|age| age > std::time::Duration::from_secs(24 * 3600));
    if !due || !directory.is_dir() {
        return 0;
    }
    let n = loader_prune_at(directory);
    let _ = std::fs::write(&stamp, b"");
    n
}

fn fnv(b: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for x in b {
        h ^= *x as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}
