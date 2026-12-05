#[cfg(feature = "test-support")]
use flate2::Compression;
#[cfg(feature = "test-support")]
use flate2::write::GzEncoder;
#[cfg(feature = "test-support")]
use std::io::Write;

pub fn nested_pending(lua: &mlua::Lua, close: mlua::Function) -> mlua::Function {
    let globals = lua.globals();
    globals.set("STARTED", false).unwrap();
    globals.set("CLOSED", false).unwrap();
    globals
        .set("pending", super::reg::test_async_fn(lua, |_, ()| std::future::pending::<mlua::Result<()>>()).unwrap())
        .unwrap();
    globals.set("closed", close).unwrap();
    let inner: mlua::Function = lua
        .load(
            r#"return function()
                local c <close> = setmetatable({}, {__close = function() closed() end})
                STARTED = true
                pending()
            end"#,
        )
        .eval()
        .unwrap();
    globals
        .set(
            "nested",
            super::reg::test_async_fn(lua, move |lua, ()| {
                let inner = inner.clone();
                async move { super::call_async::<()>(&lua, &inner, ()).await }
            })
            .unwrap(),
        )
        .unwrap();
    lua.load("return function() nested() end").eval().unwrap()
}

#[cfg(feature = "test-support")]
pub fn tar_gz(entry_name: &str, content: &[u8]) -> Vec<u8> {
    let mut tar_buf = Vec::new();
    let mut header = [0u8; 512];
    let name_bytes = entry_name.as_bytes();
    header[..name_bytes.len()].copy_from_slice(name_bytes);
    header[100..108].copy_from_slice(b"0000755\0");
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    let size_oct = format!("{:011o}\0", content.len());
    header[124..136].copy_from_slice(size_oct.as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    header[148..156].copy_from_slice(b"        ");
    header[156] = b'0';
    let sum: u32 = header.iter().map(|&b| b as u32).sum();
    let cksum = format!("{sum:06o}\0 ");
    header[148..156].copy_from_slice(cksum.as_bytes());
    tar_buf.extend_from_slice(&header);
    tar_buf.extend_from_slice(content);
    let pad = (512 - (content.len() % 512)) % 512;
    tar_buf.resize(tar_buf.len() + pad, 0);
    tar_buf.resize(tar_buf.len() + 1024, 0);

    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&tar_buf).unwrap();
    gz.finish().unwrap()
}
