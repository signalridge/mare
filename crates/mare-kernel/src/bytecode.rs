//! The Lua bytecode cache (Neovim `vim.loader` style) behind plugin and module loading, and its
//! maintenance (`mare.loader.reset` / `prune`).

use std::path::PathBuf;

use mlua::Lua;

/// Compile a Lua file through the bytecode cache (Neovim `vim.loader` style): entries live in
/// ~/.cache/mare/luac keyed by path and are valid for the same mtime + size + mare version.
pub fn compile_cached(lua: &Lua, path: &std::path::Path, chunk_name: &str) -> anyhow::Result<Vec<u8>> {
    compile_cached_at(lua, path, chunk_name, &luac_dir())
}

fn compile_cached_at(
    lua: &Lua,
    path: &std::path::Path,
    chunk_name: &str,
    directory: &std::path::Path,
) -> anyhow::Result<Vec<u8>> {
    mare_shared::exec_ctx::check_process_path(lua, "read", &path.to_string_lossy())?;
    if mare_shared::exec_ctx::current(lua).is_some() {
        // The cache is host-owned and may be outside the tool's policy. Do not inspect or
        // modify it on a tool's behalf; compile the already-checked source directly.
        let src = std::fs::read_to_string(path)?;
        let f = lua.load(&src).set_mode(mlua::chunk::ChunkMode::Text).set_name(chunk_name).into_function()?;
        return Ok(f.dump(false));
    }
    let meta = std::fs::metadata(path)?;
    let mtime = modified_nanos(&meta);
    let source = path.to_string_lossy();
    let cache = cache_path(directory, &source);
    let may_write = match std::fs::read(&cache) {
        Ok(data) => {
            if let Some(entry) = parse_entry(&data)
                && entry.source == source
                && entry.mtime == mtime
                && entry.source_size == meta.len()
            {
                return Ok(entry.code.to_vec());
            }
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => {
            tracing::warn!(path = %cache.display(), error = %e, "cannot read Lua bytecode cache; compiling source");
            false
        }
    };
    let src = std::fs::read_to_string(path)?;
    let f = lua
        .load(&src)
        .set_mode(mlua::chunk::ChunkMode::Text)
        .set_name(chunk_name)
        .into_function()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let code = f.dump(false);
    if may_write
        && let Some(d) = cache.parent()
        && std::fs::create_dir_all(d).is_ok()
    {
        let mut out = format!(
            "{CACHE_MAGIC} {} {} {mtime} {} {} {} {:016x}\n",
            env!("CARGO_PKG_VERSION"),
            lua_version(),
            meta.len(),
            source.len(),
            code.len(),
            fnv(&code),
        )
        .into_bytes();
        out.extend_from_slice(source.as_bytes());
        out.extend_from_slice(&code);
        let _ = mare_shared::paths::write_atomic_cache(&cache, &out, mare_shared::paths::WriteMode::Private);
    }
    Ok(code)
}

const CACHE_MAGIC: &str = "mare-luac-v1";

fn lua_version() -> u32 {
    // SAFETY: Lua 5.5's lua_version ignores its state argument, including a null pointer.
    unsafe { mlua::ffi::lua_version(std::ptr::null_mut()) as u32 }
}

fn modified_nanos(meta: &std::fs::Metadata) -> u128 {
    meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos())
}

struct CacheEntry<'a> {
    source: &'a str,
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
    let source_len: usize = fields.next()?.parse().ok()?;
    let code_len: usize = fields.next()?.parse().ok()?;
    let checksum = u64::from_str_radix(fields.next()?, 16).ok()?;
    if fields.next().is_some() {
        return None;
    }
    let payload = &data[header_end + 1..];
    let (source, code) = payload.split_at_checked(source_len)?;
    if code.len() != code_len || !code.starts_with(mlua::ffi::LUA_SIGNATURE) || fnv(code) != checksum {
        return None;
    }
    Some(CacheEntry { source: std::str::from_utf8(source).ok()?, mtime, source_size, code })
}

fn luac_dir() -> PathBuf {
    mare_shared::paths::cache_dir().join("luac")
}

fn cache_path(directory: &std::path::Path, source: &str) -> PathBuf {
    directory.join(format!("{:016x}.luac", fnv(source.as_bytes())))
}

/// `mare.loader.reset([path])` (Neovim `vim.loader.reset`): drop the bytecode cache, or the
/// entry of one source file. Returns how many entries were removed.
pub fn loader_reset(path: Option<&std::path::Path>) -> usize {
    let dir = luac_dir();
    if let Some(p) = path {
        let f = cache_path(&dir, &p.to_string_lossy());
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
        let data = match std::fs::read(&p) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!(path = %p.display(), error = %e, "cannot read Lua bytecode cache while pruning");
                continue;
            }
        };
        let fresh = if let Some(entry) = parse_entry(&data) {
            match std::fs::metadata(entry.source) {
                Ok(meta) => modified_nanos(&meta) == entry.mtime && meta.len() == entry.source_size,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => {
                    tracing::warn!(path = %entry.source, error = %e, "cannot inspect Lua source while pruning cache");
                    continue;
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = mare_shared::paths::temp_sibling(&std::env::temp_dir().join("mare-bytecode-test"));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn truncated_cache_body_is_recompiled_from_source() {
        let dir = TestDir::new();
        let cache_dir = dir.path().join("cache/luac");
        let source = dir.path().join("source.lua");
        std::fs::write(&source, "return 42\n").unwrap();
        let lua = Lua::new();
        let original = compile_cached_at(&lua, &source, "@source.lua", &cache_dir).unwrap();
        let cache = cache_path(&cache_dir, &source.to_string_lossy());
        let entry = std::fs::read(&cache).unwrap();
        let body_start = entry.len() - original.len();
        std::fs::write(&cache, &entry[..body_start]).unwrap();

        let recovered = compile_cached_at(&lua, &source, "@source.lua", &cache_dir).unwrap();
        assert_eq!(recovered, original, "a truncated cache must be rebuilt from Lua source");
        assert_eq!(lua.load(&recovered).eval::<i64>().unwrap(), 42);
        assert!(std::fs::metadata(cache).unwrap().len() > body_start as u64);
    }

    #[test]
    fn corrupted_cache_body_is_recompiled_from_source() {
        let dir = TestDir::new();
        let cache_dir = dir.path().join("cache/luac");
        let source = dir.path().join("source.lua");
        std::fs::write(&source, "return 42\n").unwrap();
        let lua = Lua::new();
        let original = compile_cached_at(&lua, &source, "@source.lua", &cache_dir).unwrap();
        let cache = cache_path(&cache_dir, &source.to_string_lossy());
        let mut entry = std::fs::read(&cache).unwrap();
        let last = entry.len() - 1;
        entry[last] ^= 1;
        std::fs::write(&cache, entry).unwrap();

        let recovered = compile_cached_at(&lua, &source, "@source.lua", &cache_dir).unwrap();
        assert_eq!(recovered, original, "a flipped byte must not be returned as valid bytecode");
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_cache_is_not_overwritten() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestDir::new();
        let cache_dir = dir.path().join("cache/luac");
        let source = dir.path().join("source.lua");
        std::fs::write(&source, "return 42\n").unwrap();
        let lua = Lua::new();
        let original = compile_cached_at(&lua, &source, "@source.lua", &cache_dir).unwrap();
        let cache = cache_path(&cache_dir, &source.to_string_lossy());
        std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o000)).unwrap();
        let read = std::fs::read(&cache);
        if read.is_ok() {
            // A privileged process can bypass the permission bits.
            std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o600)).unwrap();
            return;
        }
        assert_eq!(read.unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);

        let recovered = compile_cached_at(&lua, &source, "@source.lua", &cache_dir).unwrap();
        assert_eq!(recovered, original);
        assert_eq!(std::fs::metadata(&cache).unwrap().permissions().mode() & 0o777, 0);
        std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn wrong_length_and_legacy_header_are_rebuilt() {
        let dir = TestDir::new();
        let cache_dir = dir.path().join("cache/luac");
        let source = dir.path().join("source.lua");
        std::fs::write(&source, "return 42\n").unwrap();
        let lua = Lua::new();
        let original = compile_cached_at(&lua, &source, "@source.lua", &cache_dir).unwrap();
        let cache = cache_path(&cache_dir, &source.to_string_lossy());
        let valid = std::fs::read(&cache).unwrap();
        let end = valid.iter().position(|&b| b == b'\n').unwrap();
        let header = std::str::from_utf8(&valid[..end]).unwrap();
        let alter_field = |index, replacement| {
            let mut fields: Vec<_> = header.split(' ').collect();
            fields[index] = replacement;
            let mut entry = fields.join(" ").into_bytes();
            entry.push(b'\n');
            entry.extend_from_slice(&valid[end + 1..]);
            entry
        };
        let wrong_length = alter_field(6, "1");
        let wrong_runtime = alter_field(2, "0");
        let source_meta = std::fs::metadata(&source).unwrap();
        let mut old_format = format!(
            "mare-luac {} {} {} {}\n",
            env!("CARGO_PKG_VERSION"),
            modified_nanos(&source_meta),
            source_meta.len(),
            source.display()
        )
        .into_bytes();
        old_format.extend_from_slice(&original);

        for invalid in [&wrong_length, &wrong_runtime, &old_format] {
            std::fs::write(&cache, invalid).unwrap();
            assert_eq!(compile_cached_at(&lua, &source, "@source.lua", &cache_dir).unwrap(), original);
            assert_eq!(std::fs::read(&cache).unwrap(), valid, "invalid entry was not replaced");
        }
    }

    #[test]
    fn cache_hit_and_source_mtime_and_size_changes() {
        let dir = TestDir::new();
        let cache_dir = dir.path().join("cache/luac");
        let source = dir.path().join("source with space.lua");
        std::fs::write(&source, "return 42\n").unwrap();
        let lua = Lua::new();
        let original = compile_cached_at(&lua, &source, "@first.lua", &cache_dir).unwrap();
        let direct = lua.load("return 42\n").set_name("@second.lua").into_function().unwrap().dump(false);
        assert_ne!(original, direct, "chunk names distinguish compiling from a cache hit");
        assert_eq!(compile_cached_at(&lua, &source, "@second.lua", &cache_dir).unwrap(), original);

        let modified = std::fs::metadata(&source).unwrap().modified().unwrap() + std::time::Duration::from_secs(10);
        std::fs::write(&source, "return 43\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&source)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let changed = compile_cached_at(&lua, &source, "@first.lua", &cache_dir).unwrap();
        assert_eq!(lua.load(&changed).eval::<i64>().unwrap(), 43);

        std::fs::write(&source, "return 444\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&source)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let resized = compile_cached_at(&lua, &source, "@first.lua", &cache_dir).unwrap();
        assert_eq!(lua.load(&resized).eval::<i64>().unwrap(), 444);
    }

    #[test]
    fn prune_keeps_current_entries_and_removes_invalid_and_old_formats() {
        let dir = TestDir::new();
        let cache_dir = dir.path().join("cache/luac");
        let source = dir.path().join("source.lua");
        std::fs::write(&source, "return 42\n").unwrap();
        let lua = Lua::new();
        compile_cached_at(&lua, &source, "@source.lua", &cache_dir).unwrap();
        let cache = cache_path(&cache_dir, &source.to_string_lossy());
        let invalid = cache_dir.join("invalid.luac");
        let old = cache_dir.join("old.luac");
        let mut truncated = std::fs::read(&cache).unwrap();
        truncated.pop();
        std::fs::write(&invalid, truncated).unwrap();
        std::fs::write(&old, b"mare-luac 0.1.0 0 0 old-source\n").unwrap();

        assert_eq!(loader_prune_at(&cache_dir), 2);
        assert!(cache.is_file());
        assert!(!invalid.exists());
        assert!(!old.exists());
    }

    #[cfg(unix)]
    #[test]
    fn unwritable_cache_directory_still_compiles_source() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestDir::new();
        let cache_dir = dir.path().join("cache/luac");
        let source = dir.path().join("source.lua");
        std::fs::write(&source, "return 42\n").unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::set_permissions(&cache_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let probe = cache_dir.join("probe");
        match std::fs::write(&probe, b"") {
            Ok(()) => {
                // A privileged process can bypass the permission bits.
                std::fs::remove_file(probe).unwrap();
                std::fs::set_permissions(&cache_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
                return;
            }
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied),
        }
        let lua = Lua::new();
        let result = compile_cached_at(&lua, &source, "@source.lua", &cache_dir);
        std::fs::set_permissions(&cache_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let code = result.unwrap();
        assert_eq!(lua.load(&code).eval::<i64>().unwrap(), 42);
        assert_eq!(std::fs::read_dir(cache_dir).unwrap().count(), 0);
    }
}
