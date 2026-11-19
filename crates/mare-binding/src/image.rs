//! `mare.image`: load / clipboard images, downscale and encode for model input.

use std::io::Cursor;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::{DynamicImage, ImageFormat, imageops::FilterType};
use mlua::{Lua, MultiValue, Table, Value};

use mare_shared::lua::nil_err;

pub const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp"];

pub struct Encoded {
    pub data: String,
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
}

pub fn is_image_path(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| IMAGE_EXTS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Downscale so the longest side is ≤ `max_dim`, encode as PNG (JPEG for large photos).
pub fn encode(img: DynamicImage, max_dim: u32) -> anyhow::Result<Encoded> {
    let img =
        if img.width().max(img.height()) > max_dim { img.resize(max_dim, max_dim, FilterType::Lanczos3) } else { img };
    let (width, height) = (img.width(), img.height());
    let mut buf = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)?;
    let mut mime = "image/png";
    if buf.len() > 1_500_000 {
        let mut jbuf = Vec::new();
        DynamicImage::ImageRgb8(img.to_rgb8()).write_to(&mut Cursor::new(&mut jbuf), ImageFormat::Jpeg)?;
        buf = jbuf;
        mime = "image/jpeg";
    }
    Ok(Encoded { data: STANDARD.encode(&buf), mime, width, height })
}

pub fn load_bytes(bytes: &[u8], max_dim: u32) -> anyhow::Result<Encoded> {
    encode(image::load_from_memory(bytes)?, max_dim)
}

pub fn load_path(p: &Path, max_dim: u32) -> anyhow::Result<Encoded> {
    encode(image::open(p)?, max_dim)
}

/// Read an image from the system clipboard (None when the clipboard holds no image).
pub fn from_clipboard(max_dim: u32) -> anyhow::Result<Option<Encoded>> {
    let mut cb = arboard::Clipboard::new()?;
    let Ok(img) = cb.get_image() else { return Ok(None) };
    let rgba = image::RgbaImage::from_raw(img.width as u32, img.height as u32, img.bytes.into_owned())
        .ok_or_else(|| anyhow::anyhow!("invalid clipboard image"))?;
    Ok(Some(encode(DynamicImage::ImageRgba8(rgba), max_dim)?))
}

fn to_table(lua: &Lua, e: Encoded) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("type", "image")?;
    t.set("data", e.data)?;
    t.set("mime", e.mime)?;
    t.set("width", e.width)?;
    t.set("height", e.height)?;
    Ok(t)
}

pub fn install(lua: &Lua, mare: &Table, cwd: std::path::PathBuf) -> mlua::Result<()> {
    let t = lua.create_table()?;
    // load(path, {max_dim=2000}) -> {type="image", data, mime, width, height} | nil, err  (async)
    t.set(
        "load",
        lua.create_async_function(move |lua, (path, opts): (String, Option<Table>)| {
            let p = if Path::new(&path).is_absolute() { path.into() } else { cwd.join(&path) };
            // Capture the tool's policy before entering the asynchronous blocking operation.
            let checked = crate::exec_ctx::check(&lua, "read", &p.to_string_lossy());
            async move {
                checked?;
                let max = opts.and_then(|o| o.get::<Option<u32>>("max_dim").ok().flatten()).unwrap_or(2000);
                match tokio::task::spawn_blocking(move || load_path(&p, max)).await {
                    Ok(Ok(e)) => Ok(MultiValue::from_vec(vec![Value::Table(to_table(&lua, e)?)])),
                    Ok(Err(e)) => nil_err(&lua, e),
                    Err(e) => nil_err(&lua, e),
                }
            }
        })?,
    )?;
    // clipboard({max_dim}) -> image | nil  (async)
    t.set(
        "clipboard",
        lua.create_async_function(|lua, opts: Option<Table>| async move {
            let max = opts.and_then(|o| o.get::<Option<u32>>("max_dim").ok().flatten()).unwrap_or(2000);
            match tokio::task::spawn_blocking(move || from_clipboard(max)).await {
                Ok(Ok(Some(e))) => Ok(Value::Table(to_table(&lua, e)?)),
                _ => Ok(Value::Nil),
            }
        })?,
    )?;
    t.set("is_image", lua.create_function(|_, p: String| Ok(is_image_path(Path::new(&p))))?)?;
    // to_png(base64_data) -> { mime = "image/png", data = base64 } | nil, err
    t.set(
        "to_png",
        lua.create_function(|lua, data_b64: String| {
            let bytes = match STANDARD.decode(data_b64.trim()) {
                Ok(b) => b,
                Err(e) => return nil_err(lua, e),
            };
            let img = match image::load_from_memory(&bytes) {
                Ok(i) => i,
                Err(e) => return nil_err(lua, e),
            };
            let mut buf = Vec::new();
            if let Err(e) = img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png) {
                return nil_err(lua, e);
            }
            let out = lua.create_table()?;
            out.set("mime", "image/png")?;
            out.set("data", STANDARD.encode(&buf))?;
            Ok(MultiValue::from_vec(vec![Value::Table(out)]))
        })?,
    )?;
    mare.set("image", t)?;
    Ok(())
}
