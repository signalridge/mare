//! Bounded binary access to the same managed output handles as UTF-8 spill storage.
//! No second namespace, path scheme, persistence lifecycle, or permission bypass.
use super::*;
use std::io::Read;

pub const MAX_BYTES: usize = 8 * 1024 * 1024;

fn page_bytes(path: &Path, cursor: u64, limit: usize) -> mlua::Result<(Vec<u8>, bool, u64, u64)> {
    if limit == 0 || limit > MAX_BYTES {
        return Err(rt_err("spill byte limit must be 1..8388608"));
    }
    let mut file = open_read(path)?;
    let size = file.metadata().map_err(rt_err)?.len();
    if cursor > size {
        return Err(rt_err("spill byte cursor exceeds output size"));
    }
    file.seek(SeekFrom::Start(cursor)).map_err(rt_err)?;
    let mut bytes = Vec::with_capacity((size - cursor).min(limit as u64) as usize);
    file.take(limit as u64).read_to_end(&mut bytes).map_err(rt_err)?;
    let next = cursor + bytes.len() as u64;
    Ok((bytes, next < size, next, size))
}

pub(super) fn install(lua: &Lua, api: &Table, store: std::sync::Arc<local::Store>) -> mlua::Result<()> {
    let save_store = store.clone();
    api.set(
        "save_bytes",
        lua.create_async_function(move |lua, (owner, value, opts): (String, mlua::LuaString, Option<Table>)| {
            let store = save_store.clone();
            async move {
                if value.as_bytes().len() > MAX_BYTES {
                    return Err(rt_err("spill binary output exceeds 8388608 bytes"));
                }
                let save_opts = parse_save_opts(opts.as_ref())?;
                save_value(&lua, &store, owner, value.as_bytes().to_vec(), save_opts).await
            }
        })?,
    )?;
    api.set(
        "read_bytes",
        lua.create_async_function(move |lua, (owner, handle, opts): (String, String, Option<Table>)| {
            let store = store.clone();
            async move {
                let _lease = store.lease().await?;
                let base = store.config.root.clone();
                let path = path_for_handle(&base, &owner, &handle)?;
                if let Some(opts) = &opts {
                    for item in opts.clone().pairs::<String, mlua::Value>() {
                        let (key, _) = item?;
                        if !matches!(key.as_str(), "cursor" | "limit") {
                            return Err(rt_err(format!("unknown spill byte option: {key}")));
                        }
                    }
                }
                let cursor = opts.as_ref().map(|o| o.get::<Option<u64>>("cursor")).transpose()?.flatten().unwrap_or(0);
                let limit = opts
                    .as_ref()
                    .map(|o| o.get::<Option<usize>>("limit"))
                    .transpose()?
                    .flatten()
                    .unwrap_or(1024 * 1024);
                if limit == 0 || limit > MAX_BYTES {
                    return Err(rt_err("spill byte limit must be 1..8388608"));
                }
                check(&lua, &path, true)?;
                let (bytes, more, next, size) = tokio::task::spawn_blocking(move || {
                    validate(&base, &path).map_err(|e| e.to_string())?;
                    page_bytes(&path, cursor, limit).map_err(|e| e.to_string())
                })
                .await
                .map_err(rt_err)?
                .map_err(rt_err)?;
                let out = lua.create_table()?;
                out.set("bytes", lua.create_string(&bytes)?)?;
                out.set("more", more)?;
                out.set("next_byte", next)?;
                out.set("size", size)?;
                Ok(out)
            }
        })?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binary_roundtrip_pages_and_text_compatibility() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("output");
        let data = [0, 255, 137, 80, 78, 71, 13, 10, 26, 10];
        let path = save(&base, "session", &data).unwrap();
        validate(&base, &path).unwrap();
        assert_eq!(page_bytes(&path, 0, 4).unwrap(), (data[..4].to_vec(), true, 4, 10));
        assert_eq!(page_bytes(&path, 4, 8).unwrap(), (data[4..].to_vec(), false, 10, 10));
        assert_eq!(page_bytes(&path, 10, 8).unwrap(), (vec![], false, 10, 10));
        assert!(page_bytes(&path, 11, 1).is_err());
        assert!(page_bytes(&path, 0, MAX_BYTES + 1).is_err());
        assert!(page_bytes(&path, 0, 0).is_err());
        assert!(page(&path, 1, 200, 0).is_err());
        let text = save(&base, "session", "中文\n".as_bytes()).unwrap();
        assert_eq!(page_bytes(&text, 0, 100).unwrap().0, "中文\n".as_bytes());
        assert_eq!(page(&text, 1, 200, 0).unwrap().0, "中文\n");
    }
}
