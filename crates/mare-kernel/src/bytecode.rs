//! The Lua bytecode cache (Neovim `vim.loader` style) behind third-party and user Lua loading,
//! and its maintenance (`mare.loader.reset` / `prune`).

use std::hash::Hasher;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mlua::{Function, Lua, Table};

const RACY_MTIME_WINDOW: Duration = Duration::from_secs(2);

/// Load a Lua file directly into an executable [`Function`] through the bytecode cache, scoped by
/// optional `owner_path`. Corrupt or incompatible cached bytecode falls back to compiling source
/// and replaces the cache entry atomically.
pub fn load_cached_chunk(
    lua: &Lua,
    owner_path: Option<&Path>,
    path: &Path,
    chunk_name: &str,
    env: Option<Table>,
) -> anyhow::Result<Function> {
    load_cached_chunk_at(lua, owner_path, path, chunk_name, env, &luac_dir())
}

fn is_racy_mtime(meta: &std::fs::Metadata) -> bool {
    let Ok(mtime) = meta.modified() else {
        return true;
    };
    match SystemTime::now().duration_since(mtime) {
        Ok(age) => age < RACY_MTIME_WINDOW,
        Err(_) => true,
    }
}

fn has_non_dir_ancestor(path: &Path) -> bool {
    path.ancestors().skip(1).any(|ancestor| match std::fs::symlink_metadata(ancestor) {
        Ok(meta) if meta.file_type().is_symlink() => std::fs::metadata(ancestor).is_ok_and(|m| !m.is_dir()),
        Ok(meta) => !meta.is_dir(),
        Err(_) => false,
    })
}

fn read_cache_if_trusted(directory: &Path, cache: &Path) -> (Option<Vec<u8>>, bool) {
    match std::fs::symlink_metadata(directory) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !has_non_dir_ancestor(directory) => return (None, true),
        Ok(_) => {
            if !mare_shared::private::is_private_owned_dir(directory) {
                tracing::warn!(
                    path = %directory.display(),
                    "Lua bytecode cache directory is not private and user-owned; compiling source"
                );
                return (None, false);
            }
        }
        Err(e) => {
            tracing::warn!(
                path = %directory.display(),
                error = %e,
                "cannot inspect Lua bytecode cache directory; compiling source"
            );
            return (None, false);
        }
    }
    match std::fs::symlink_metadata(cache) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (None, true),
        Ok(_) => {
            if !mare_shared::private::is_private_owned_file(cache) {
                tracing::warn!(
                    path = %cache.display(),
                    "Lua bytecode cache entry is not private and user-owned; compiling source"
                );
                return (None, false);
            }
        }
        Err(e) => {
            tracing::warn!(path = %cache.display(), error = %e, "cannot inspect Lua bytecode cache; compiling source");
            return (None, false);
        }
    }
    match std::fs::read(cache) {
        Ok(data) => (Some(data), true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, true),
        Err(e) => {
            tracing::warn!(path = %cache.display(), error = %e, "cannot read Lua bytecode cache; compiling source");
            (None, false)
        }
    }
}

struct SourceRead {
    bytes: Vec<u8>,
    stable: Option<(u128, u64)>,
}

fn read_source_with_meta(path: &Path) -> std::io::Result<SourceRead> {
    let mut file = std::fs::File::open(path)?;
    let before = file.metadata()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let after = file.metadata().ok();
    let stable = after
        .filter(|a| {
            !is_racy_mtime(a)
                && modified_nanos(a) == modified_nanos(&before)
                && a.len() == before.len()
                && a.len() == bytes.len() as u64
        })
        .map(|a| (modified_nanos(&a), a.len()));
    Ok(SourceRead { bytes, stable })
}

fn compile_source_fn(lua: &Lua, src: &[u8], chunk_name: &str, env: Option<Table>) -> anyhow::Result<Function> {
    let mut chunk = lua.load(src).set_mode(mlua::chunk::ChunkMode::Text).set_name(chunk_name);
    if let Some(env) = env {
        chunk = chunk.set_environment(env);
    }
    chunk.into_function().map_err(|e| anyhow::anyhow!("{e}"))
}

fn load_binary_fn(lua: &Lua, code: &[u8], chunk_name: &str, env: Option<Table>) -> mlua::Result<Function> {
    let mut chunk = lua.load(code).set_mode(mlua::chunk::ChunkMode::Binary).set_name(chunk_name);
    if let Some(env) = env {
        chunk = chunk.set_environment(env);
    }
    chunk.into_function()
}

fn encode_cache_path(path: &Path) -> Option<Vec<u8>> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(path.as_os_str().as_bytes().to_vec())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let mut bytes = Vec::with_capacity(path.as_os_str().len() * 2);
        for unit in path.as_os_str().encode_wide() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        Some(bytes)
    }
    #[cfg(not(any(unix, windows)))]
    {
        path.to_str().map(|s| s.as_bytes().to_vec())
    }
}

fn decode_cache_path(bytes: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(OsString::from_vec(bytes.to_vec())))
    }
    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        if bytes.len() % 2 != 0 {
            return None;
        }
        let wide: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        Some(PathBuf::from(OsString::from_wide(&wide)))
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::str::from_utf8(bytes).ok().map(PathBuf::from)
    }
}

fn write_cache_entry(cache: &Path, owner: &[u8], source: &[u8], mtime: u128, source_size: u64, code: &[u8]) {
    if let Some(d) = cache.parent()
        && mare_shared::private::create_dir_all(d).is_ok()
        && mare_shared::private::is_private_owned_dir(d)
    {
        let mut out = format!(
            "{CACHE_MAGIC} {} {} {mtime} {source_size} {} {} {} {:016x}\n",
            env!("CARGO_PKG_VERSION"),
            lua_version(),
            owner.len(),
            source.len(),
            code.len(),
            fnv(code),
        )
        .into_bytes();
        out.extend_from_slice(owner);
        out.extend_from_slice(source);
        out.extend_from_slice(code);
        let _ = mare_shared::paths::write_atomic_cache(cache, &out, mare_shared::paths::WriteMode::Private);
    }
}

fn load_cached_chunk_at(
    lua: &Lua,
    owner_path: Option<&Path>,
    path: &Path,
    chunk_name: &str,
    env: Option<Table>,
    directory: &Path,
) -> anyhow::Result<Function> {
    mare_shared::exec_ctx::check_process_path(lua, "read", &path.to_string_lossy())?;
    if mare_shared::exec_ctx::current(lua).is_some() {
        let src = std::fs::read(path)?;
        return compile_source_fn(lua, &src, chunk_name, env);
    }
    let meta = std::fs::metadata(path)?;
    let mtime = modified_nanos(&meta);
    let owner_bytes = match owner_path {
        Some(owner) => encode_cache_path(&normalize_cache_path(owner)),
        None => Some(Vec::new()),
    };
    let source_bytes = encode_cache_path(&normalize_cache_path(path));
    let Some((owner, source)) = owner_bytes.zip(source_bytes) else {
        let src = std::fs::read(path)?;
        return compile_source_fn(lua, &src, chunk_name, env);
    };
    let cache = cache_path_for(directory, &owner, &source);
    let (cached_bytes, may_write) = read_cache_if_trusted(directory, &cache);
    if let Some(data) = cached_bytes
        && let Some(entry) = parse_entry(&data)
        && entry.owner == owner.as_slice()
        && entry.source == source.as_slice()
        && entry.mtime == mtime
        && entry.source_size == meta.len()
    {
        match load_binary_fn(lua, entry.code, chunk_name, env.clone()) {
            Ok(f) => return Ok(f),
            Err(e) => {
                tracing::warn!(
                    path = %cache.display(),
                    error = %e,
                    "corrupt Lua bytecode cache; recompiling from source"
                );
            }
        }
    }
    let read = read_source_with_meta(path)?;
    let f = compile_source_fn(lua, &read.bytes, chunk_name, env)?;
    if may_write && let Some((stable_mtime, stable_size)) = read.stable {
        let code = f.dump(false);
        write_cache_entry(&cache, &owner, &source, stable_mtime, stable_size, &code);
    }
    Ok(f)
}

const CACHE_MAGIC: &str = "mare-luac-v3";

fn lua_version() -> u32 {
    // SAFETY: Lua 5.5's lua_version ignores its state argument, including a null pointer.
    unsafe { mlua::ffi::lua_version(std::ptr::null_mut()) as u32 }
}

fn modified_nanos(meta: &std::fs::Metadata) -> u128 {
    meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos())
}

struct CacheEntry<'a> {
    owner: &'a [u8],
    source: &'a [u8],
    mtime: u128,
    source_size: u64,
    code: &'a [u8],
}

fn parse_entry(data: &[u8]) -> Option<CacheEntry<'_>> {
    let header_end = data.iter().position(|&b| b == b'\n')?;
    let mut fields = std::str::from_utf8(&data[..header_end]).ok()?.split(' ');
    if fields.next()? != CACHE_MAGIC || fields.next()? != env!("CARGO_PKG_VERSION") {
        return None;
    }
    if fields.next()?.parse::<u32>().ok()? != lua_version() {
        return None;
    }
    let mtime = fields.next()?.parse().ok()?;
    let source_size = fields.next()?.parse().ok()?;
    let owner_len: usize = fields.next()?.parse().ok()?;
    let source_len: usize = fields.next()?.parse().ok()?;
    let code_len: usize = fields.next()?.parse().ok()?;
    let checksum = u64::from_str_radix(fields.next()?, 16).ok()?;
    if fields.next().is_some() {
        return None;
    }
    let payload = &data[header_end + 1..];
    let (owner, rest) = payload.split_at_checked(owner_len)?;
    let (source, code) = rest.split_at_checked(source_len)?;
    if code.len() != code_len || !code.starts_with(mlua::ffi::LUA_SIGNATURE) || fnv(code) != checksum {
        return None;
    }
    Some(CacheEntry { owner, source, mtime, source_size, code })
}

fn luac_dir() -> PathBuf {
    mare_shared::paths::cache_dir().join("luac")
}

#[cfg(test)]
fn cache_path(directory: &Path, source: &str) -> PathBuf {
    let encoded = encode_cache_path(&normalize_cache_path(Path::new(source))).unwrap_or_default();
    cache_path_for(directory, &[], &encoded)
}

fn cache_path_for(directory: &Path, owner: &[u8], source: &[u8]) -> PathBuf {
    let mut h = fnv::FnvHasher::default();
    h.write(env!("CARGO_PKG_VERSION").as_bytes());
    h.write(&[0]);
    h.write(&lua_version().to_le_bytes());
    h.write(&[0]);
    if !owner.is_empty() {
        h.write(owner);
        h.write(&[0]);
    }
    h.write(source);
    directory.join(format!("{:016x}.luac", h.finish()))
}

fn normalize_cache_path(path: &Path) -> PathBuf {
    if let Ok(canon) = dunce::canonicalize(path) {
        return canon;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `mare.loader.reset([path])` (Neovim `vim.loader.reset`): drop the bytecode cache, or all
/// entries for one source file (including owner-scoped entries). Returns how many entries were
/// removed.
pub fn loader_reset(path: Option<&Path>) -> usize {
    loader_reset_at(&luac_dir(), path)
}

fn loader_reset_at(directory: &Path, path: Option<&Path>) -> usize {
    if let Some(p) = path {
        let raw_target = encode_cache_path(p);
        let norm_path = normalize_cache_path(p);
        let norm_target = encode_cache_path(&norm_path);
        let mut n = 0;
        if let Some(raw) = raw_target.as_deref() {
            let direct = cache_path_for(directory, &[], raw);
            if std::fs::remove_file(&direct).is_ok() {
                n += 1;
            }
        }
        if let Some(norm) = norm_target.as_deref()
            && raw_target.as_deref() != Some(norm)
        {
            let direct_norm = cache_path_for(directory, &[], norm);
            if std::fs::remove_file(&direct_norm).is_ok() {
                n += 1;
            }
        }
        for e in std::fs::read_dir(directory).into_iter().flatten().flatten() {
            let entry_path = e.path();
            if entry_path.extension().is_none_or(|x| x != "luac") {
                continue;
            }
            let Ok(data) = std::fs::read(&entry_path) else {
                continue;
            };
            if let Some(parsed) = parse_entry(&data) {
                let matches = raw_target.as_deref().is_some_and(|raw| parsed.source == raw)
                    || norm_target.as_deref().is_some_and(|norm| parsed.source == norm)
                    || decode_cache_path(parsed.source).is_some_and(|s| normalize_cache_path(&s) == norm_path);
                if matches && std::fs::remove_file(&entry_path).is_ok() {
                    n += 1;
                }
            }
        }
        return n;
    }
    let mut n = 0;
    for e in std::fs::read_dir(directory).into_iter().flatten().flatten() {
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

fn loader_prune_at(directory: &Path) -> usize {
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
                    .is_some_and(|age| age > Duration::from_secs(600))
            };
            if p.extension().is_some_and(|x| x.to_string_lossy().starts_with("tmp"))
                && stale()
                && std::fs::remove_file(&p).is_ok()
            {
                n += 1;
            }
            continue;
        }
        let data = match std::fs::read(&p) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!(path = %p.display(), error = %e, "cannot read Lua bytecode cache while pruning");
                continue;
            }
        };
        let fresh = if let Some(entry) = parse_entry(&data) {
            let owner_ok = if entry.owner.is_empty() {
                true
            } else if let Some(owner_path) = decode_cache_path(entry.owner) {
                match std::fs::metadata(&owner_path) {
                    Ok(_) => true,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                    Err(e) => {
                        tracing::warn!(
                            path = %owner_path.display(),
                            error = %e,
                            "cannot inspect Lua owner while pruning cache"
                        );
                        continue;
                    }
                }
            } else {
                false
            };
            if !owner_ok {
                false
            } else if let Some(source_path) = decode_cache_path(entry.source) {
                match std::fs::metadata(&source_path) {
                    Ok(meta) => modified_nanos(&meta) == entry.mtime && meta.len() == entry.source_size,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                    Err(e) => {
                        tracing::warn!(
                            path = %source_path.display(),
                            error = %e,
                            "cannot inspect Lua source while pruning cache"
                        );
                        continue;
                    }
                }
            } else {
                false
            }
        } else {
            false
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
pub fn loader_prune_if_due_at(directory: &Path) -> usize {
    let stamp = directory.join(".pruned");
    let due = std::fs::metadata(&stamp)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_none_or(|age| age > Duration::from_secs(24 * 3600));
    if !due || !directory.is_dir() {
        return 0;
    }
    let n = loader_prune_at(directory);
    let _ = mare_shared::paths::write_atomic_cache(&stamp, b"", mare_shared::paths::WriteMode::Private);
    n
}

fn fnv(b: &[u8]) -> u64 {
    let mut h = fnv::FnvHasher::default();
    h.write(b);
    h.finish()
}

// `#[path]` comes first so the event-registry emit scan (mare-cli tests/suite/event_registry.rs) still cuts this
// file at the test module, not at the earlier test-only items above.
#[path = "bytecode_tests.rs"]
#[cfg(test)]
mod tests;
