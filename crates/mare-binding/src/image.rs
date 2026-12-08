//! `mare.image`: load / clipboard images, downscale and encode for model input.

use std::io::{Cursor, Read};
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageFormat, ImageReader, Limits, imageops::FilterType};
use mlua::{Lua, MultiValue, Table, Value};

use mare_shared::lua::nil_err;

pub const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp"];
const MAX_INPUT_BYTES: usize = 32 * 1024 * 1024;
const MAX_DECODED_PIXELS: u64 = 4096 * 4096;
const MAX_IMAGE_DIM: u32 = 16_384;
const MAX_ALLOC_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_MAX_DIM: u32 = 2000;
const MAX_ENCODED_BYTES: usize = 1_500_000;
const DEFAULT_JPEG_QUALITY: u8 = 75;
const LOWER_JPEG_QUALITIES: &[u8] = &[70, 55, 40];

fn decoder_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_ALLOC_BYTES);
    limits
}

/// Decode encoded image bytes only after checking byte length and header dimensions
/// against [`MAX_DECODED_PIXELS`] and decoder allocation limits.
fn decode_limited(bytes: &[u8]) -> anyhow::Result<(DynamicImage, ImageFormat)> {
    if bytes.len() > MAX_INPUT_BYTES {
        anyhow::bail!("image payload exceeds {MAX_INPUT_BYTES} byte limit");
    }
    let mut dim_reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let format = dim_reader.format().ok_or_else(|| anyhow::anyhow!("unsupported image format"))?;
    dim_reader.limits(decoder_limits());
    let (w, h) = dim_reader.into_dimensions()?;
    if w as u64 * h as u64 > MAX_DECODED_PIXELS {
        anyhow::bail!("image dimensions {w}x{h} exceed {MAX_DECODED_PIXELS} pixel limit");
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(decoder_limits());
    Ok((reader.decode()?, format))
}

fn preserved_source_mime(format: ImageFormat) -> Option<&'static str> {
    match format {
        ImageFormat::Png => Some("image/png"),
        ImageFormat::Jpeg => Some("image/jpeg"),
        _ => None,
    }
}

fn encode_jpeg(rgb: &image::RgbImage, quality: u8) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::new();
    JpegEncoder::new_with_quality(&mut buf, quality).encode_image(rgb)?;
    Ok(buf)
}

fn next_downscale_max_dim(cur_max: u32, cur_bytes: usize) -> u32 {
    let scale = ((MAX_ENCODED_BYTES as f64) / (cur_bytes as f64)).sqrt() * 0.9;
    ((cur_max as f64) * scale).floor().clamp(1.0, (cur_max - 1) as f64) as u32
}

pub struct Encoded {
    pub data: String,
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
}

pub struct ValidatedImage {
    pub data: String,
    pub mime: &'static str,
}

/// Validate base64-encoded image bytes against magic bytes and bounded decode, returning the
/// trimmed base64 alongside the real detected MIME type (`image/png`, `image/jpeg`, `image/gif`,
/// or `image/webp`).
pub fn validate_base64(data_b64: &str) -> Result<ValidatedImage, String> {
    let trimmed = data_b64.trim();
    if trimmed.is_empty() {
        return Err("empty image data".into());
    }
    if trimmed.len() > MAX_INPUT_BYTES.div_ceil(3) * 4 + 4 {
        return Err(format!("image payload exceeds {MAX_INPUT_BYTES} byte limit"));
    }
    let bytes = STANDARD.decode(trimmed).map_err(|e| format!("invalid base64 image data: {e}"))?;
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(format!("image payload exceeds {MAX_INPUT_BYTES} byte limit"));
    }
    let format = image::guess_format(&bytes).map_err(|e| format!("unrecognized image format: {e}"))?;
    let mime = match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::Gif => "image/gif",
        ImageFormat::WebP => "image/webp",
        other => return Err(format!("unsupported image format {other:?}; expected PNG, JPEG, GIF, or WebP")),
    };
    decode_limited(&bytes).map_err(|e| format!("corrupt or undecodable image: {e}"))?;
    Ok(ValidatedImage { data: trimmed.to_string(), mime })
}

pub fn is_image_path(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| IMAGE_EXTS.contains(&e.to_ascii_lowercase().as_str()))
}

fn is_opaque(img: &DynamicImage) -> bool {
    if !img.color().has_alpha() {
        return true;
    }
    match img {
        DynamicImage::ImageRgba8(i) => i.pixels().all(|p| p.0[3] == u8::MAX),
        DynamicImage::ImageLumaA8(i) => i.pixels().all(|p| p.0[1] == u8::MAX),
        DynamicImage::ImageRgba16(i) => i.pixels().all(|p| p.0[3] == u16::MAX),
        DynamicImage::ImageLumaA16(i) => i.pixels().all(|p| p.0[1] == u16::MAX),
        DynamicImage::ImageRgba32F(i) => i.pixels().all(|p| p.0[3] >= 1.0),
        _ => img.to_rgba8().pixels().all(|p| p.0[3] == u8::MAX),
    }
}

/// Downscale so the longest side is ≤ `max_dim` and keep the encoded payload ≤ `MAX_ENCODED_BYTES`.
/// For opaque images, pick the smaller of PNG and JPEG at default quality; if neither fits, try
/// lower JPEG qualities and then keep downscaling until within `MAX_ENCODED_BYTES`. For transparent
/// inputs, always preserve alpha as PNG (downscaling further if needed).
pub fn encode(img: DynamicImage, max_dim: u32) -> anyhow::Result<Encoded> {
    let max_dim = max_dim.max(1);
    let initial =
        if img.width().max(img.height()) > max_dim { img.resize(max_dim, max_dim, FilterType::Lanczos3) } else { img };
    if is_opaque(&initial) {
        let base = DynamicImage::ImageRgb8(initial.to_rgb8());
        let mut cur = base.clone();
        loop {
            let mut png_buf = Vec::new();
            cur.write_to(&mut Cursor::new(&mut png_buf), ImageFormat::Png)?;
            let rgb = cur.as_rgb8().expect("opaque image converted to Rgb8");
            let jpeg_buf = encode_jpeg(rgb, DEFAULT_JPEG_QUALITY)?;
            let (best_buf, best_mime) =
                if jpeg_buf.len() < png_buf.len() { (jpeg_buf, "image/jpeg") } else { (png_buf, "image/png") };
            if best_buf.len() <= MAX_ENCODED_BYTES {
                return Ok(Encoded {
                    data: STANDARD.encode(&best_buf),
                    mime: best_mime,
                    width: cur.width(),
                    height: cur.height(),
                });
            }
            let mut smallest_len = best_buf.len();
            for &quality in LOWER_JPEG_QUALITIES {
                let candidate = encode_jpeg(rgb, quality)?;
                if candidate.len() <= MAX_ENCODED_BYTES {
                    return Ok(Encoded {
                        data: STANDARD.encode(&candidate),
                        mime: "image/jpeg",
                        width: cur.width(),
                        height: cur.height(),
                    });
                }
                smallest_len = smallest_len.min(candidate.len());
            }
            let cur_max = cur.width().max(cur.height());
            if cur_max <= 1 {
                anyhow::bail!("encoded image ({smallest_len} bytes) exceeds {MAX_ENCODED_BYTES} byte limit");
            }
            let next_max = next_downscale_max_dim(cur_max, smallest_len);
            cur = DynamicImage::ImageRgb8(base.resize(next_max, next_max, FilterType::Lanczos3).to_rgb8());
        }
    } else {
        let mut cur = initial.clone();
        let mut buf = Vec::new();
        cur.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)?;
        while buf.len() > MAX_ENCODED_BYTES {
            let cur_max = cur.width().max(cur.height());
            if cur_max <= 1 {
                anyhow::bail!("encoded transparent PNG ({} bytes) exceeds {MAX_ENCODED_BYTES} byte limit", buf.len());
            }
            let next_max = next_downscale_max_dim(cur_max, buf.len());
            cur = initial.resize(next_max, next_max, FilterType::Lanczos3);
            buf.clear();
            cur.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)?;
        }
        Ok(Encoded { data: STANDARD.encode(&buf), mime: "image/png", width: cur.width(), height: cur.height() })
    }
}

pub fn load_bytes(bytes: &[u8], max_dim: u32) -> anyhow::Result<Encoded> {
    let max_dim = max_dim.max(1);
    let (img, format) = decode_limited(bytes)?;
    if let Some(mime) = preserved_source_mime(format)
        && img.width().max(img.height()) <= max_dim
        && bytes.len() <= MAX_ENCODED_BYTES
    {
        return Ok(Encoded { data: STANDARD.encode(bytes), mime, width: img.width(), height: img.height() });
    }
    encode(img, max_dim)
}

pub fn load_path(p: &Path, max_dim: u32) -> anyhow::Result<Encoded> {
    let file = crate::fs::open_no_follow(p, None)?;
    let mut bytes = Vec::new();
    file.take(MAX_INPUT_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    load_bytes(&bytes, max_dim)
}

/// Read an image from the system clipboard (None when the clipboard holds no image).
pub fn from_clipboard(max_dim: u32) -> anyhow::Result<Option<Encoded>> {
    #[cfg(target_os = "macos")]
    {
        // Scope stderr suppression tightly to AppKit / arboard pasteboard reads before any
        // bounded image decoding or encoding runs.
        let raw = {
            let _quiet = crate::clipboard::SuppressStderr::new();
            let mut cb = arboard::Clipboard::new().map_err(|e| crate::clipboard::format_arboard_error(&e, true))?;
            collect_mac_pasteboard_raw(
                &mut cb,
                macos_pasteboard_files,
                macos_pasteboard_image_bytes,
                arboard::Clipboard::get_image,
            )
        };
        resolve_mac_pasteboard_raw(raw, max_dim)
    }
    #[cfg(target_os = "linux")]
    {
        from_linux_clipboard(max_dim)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let mut cb = arboard::Clipboard::new().map_err(|e| crate::clipboard::format_arboard_error(&e, true))?;
        clipboard_image(cb.get_image(), max_dim)
    }
}

#[cfg(any(target_os = "linux", test))]
const WAYLAND_IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/jpg", "image/webp", "image/gif", "image/bmp"];

#[cfg(any(target_os = "linux", test))]
const WL_PASTE_LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

#[cfg(any(target_os = "linux", test))]
const WL_PASTE_LIST_MAX_BYTES: usize = 64 * 1024;

#[cfg(any(target_os = "linux", test))]
const WL_PASTE_IMAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

#[cfg(any(target_os = "linux", test))]
const WSL_POWERSHELL_IMAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Static PowerShell script for WSL Windows clipboard image reads (zero user interpolation).
/// Prefers the registered `"PNG"` clipboard stream (preserving alpha/lossless bytes), falling back
/// to `System.Windows.Forms.Clipboard::GetImage()` saved as PNG, writing raw PNG bytes to stdout.
/// Exits 0 with empty stdout when no image is on the clipboard, exits 2 when over `MAX_INPUT_BYTES`,
/// or exits 3 when bitmap dimensions exceed `MAX_IMAGE_DIM` / `MAX_DECODED_PIXELS`.
#[cfg(any(target_os = "linux", test))]
const WSL_POWERSHELL_IMAGE_SCRIPT: &str = "\
$ErrorActionPreference = 'Stop'; \
Add-Type -AssemblyName System.Windows.Forms; \
Add-Type -AssemblyName System.Drawing; \
$max = 33554432; \
$stdout = [Console]::OpenStandardOutput(); \
$data = [System.Windows.Forms.Clipboard]::GetDataObject(); \
if ($null -ne $data -and $data.GetDataPresent('PNG')) { \
  $png = $data.GetData('PNG'); \
  if ($png -is [System.IO.MemoryStream]) { \
    try { \
      if ($png.Length -gt $max) { exit 2 }; \
      if ($png.Length -gt 0) { $png.WriteTo($stdout); $stdout.Flush(); exit 0 } \
    } finally { $png.Dispose() } \
  } elseif ($png -is [System.IO.Stream]) { \
    try { \
      $ms = New-Object System.IO.MemoryStream; \
      try { \
        $buf = New-Object byte[] 65536; \
        while (($n = $png.Read($buf, 0, $buf.Length)) -gt 0) { \
          if (($ms.Length + $n) -gt $max) { exit 2 }; \
          $ms.Write($buf, 0, $n) \
        }; \
        if ($ms.Length -gt 0) { $ms.WriteTo($stdout); $stdout.Flush(); exit 0 } \
      } finally { $ms.Dispose() } \
    } finally { $png.Dispose() } \
  } \
}; \
$img = [System.Windows.Forms.Clipboard]::GetImage(); \
if ($null -ne $img) { \
  try { \
    if ($img.Width -le 0 -or $img.Height -le 0 -or $img.Width -gt 16384 -or $img.Height -gt 16384 -or ([int64]$img.Width * [int64]$img.Height) -gt 16777216) { exit 3 }; \
    $ms = New-Object System.IO.MemoryStream; \
    try { \
      $img.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png); \
      if ($ms.Length -gt $max) { exit 2 }; \
      if ($ms.Length -gt 0) { $ms.WriteTo($stdout); $stdout.Flush() } \
    } finally { $ms.Dispose() } \
  } finally { $img.Dispose() } \
}";

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug)]
struct LinuxClipboardEnv {
    wayland_display: bool,
    x11_display: bool,
    wsl: bool,
}

#[cfg(target_os = "linux")]
impl LinuxClipboardEnv {
    fn detect() -> Self {
        let non_empty = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
        Self {
            wayland_display: non_empty("WAYLAND_DISPLAY"),
            x11_display: non_empty("DISPLAY"),
            wsl: crate::clipboard::is_wsl(),
        }
    }
}

#[cfg(any(target_os = "linux", test))]
enum ClipboardImageAttempt {
    /// Decoded and validated image ready to attach.
    Image(Encoded),
    /// Backend succeeded and confirmed no supported image is on the clipboard.
    NoImage,
    /// Backend could not be reached or failed operationally; caller may try a fallback.
    Unavailable(anyhow::Error),
    /// A real image payload violated Mare's hard limits (size/pixel budget/corrupt); must propagate.
    InvalidPayload(anyhow::Error),
}

#[cfg(any(target_os = "linux", test))]
fn base_mime_type(raw: &str) -> String {
    raw.split(';').next().unwrap_or(raw).trim().to_ascii_lowercase()
}

/// Select offered Wayland MIME types supported by Mare's image loader, in preference order.
/// Preserves the exact advertised MIME string for `wl-paste --type <mime>` while deduplicating
/// by normalized base type.
#[cfg(any(target_os = "linux", test))]
fn select_wayland_image_mimes(list_types_output: &str) -> Vec<String> {
    let offered: Vec<(&str, String)> = list_types_output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|raw| (raw, base_mime_type(raw)))
        .collect();

    let mut selected = Vec::new();
    for &preferred in WAYLAND_IMAGE_MIMES {
        if let Some((raw, _)) = offered.iter().find(|(_, base)| base == preferred) {
            selected.push((*raw).to_string());
        }
    }
    selected
}

#[cfg(any(target_os = "linux", test))]
fn is_wl_paste_empty_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("nothing is copied")
        || lower.contains("no selection")
        || lower.contains("no suitable type of content")
        || lower.contains("not available as requested type")
        || lower.contains("clipboard is empty")
}

#[cfg(any(target_os = "linux", test))]
fn is_image_limit_error(err: &anyhow::Error) -> bool {
    if err.downcast_ref::<image::ImageError>().is_some_and(|e| matches!(e, image::ImageError::Limits(_))) {
        return true;
    }
    let msg = err.to_string();
    msg.contains("byte limit") || msg.contains("pixel limit") || msg.contains("dimension limit")
}

#[cfg(any(target_os = "linux", test))]
fn read_wayland_clipboard_image_with<F>(mut run_cmd: F, max_dim: u32) -> ClipboardImageAttempt
where
    F: FnMut(&str, &[&str], std::time::Duration, usize) -> Result<Vec<u8>, crate::clipboard::BoundedCommandError>,
{
    use crate::clipboard::BoundedCommandError;

    let list_bytes = match run_cmd("wl-paste", &["--list-types"], WL_PASTE_LIST_TIMEOUT, WL_PASTE_LIST_MAX_BYTES) {
        Ok(bytes) => bytes,
        Err(BoundedCommandError::NonZero { stderr, .. }) if is_wl_paste_empty_error(&stderr) => {
            return ClipboardImageAttempt::NoImage;
        }
        Err(err) => return ClipboardImageAttempt::Unavailable(anyhow::anyhow!("Wayland clipboard: {err}")),
    };

    let list_text = String::from_utf8_lossy(&list_bytes);
    let mimes = select_wayland_image_mimes(&list_text);
    if mimes.is_empty() {
        return ClipboardImageAttempt::NoImage;
    }

    let mut first_decode_err: Option<anyhow::Error> = None;
    let mut first_unavailable_err: Option<anyhow::Error> = None;
    for mime in &mimes {
        match run_cmd("wl-paste", &["--no-newline", "--type", mime.as_str()], WL_PASTE_IMAGE_TIMEOUT, MAX_INPUT_BYTES) {
            Ok(bytes) => {
                if bytes.is_empty() {
                    continue;
                }
                match load_bytes(&bytes, max_dim) {
                    Ok(encoded) => return ClipboardImageAttempt::Image(encoded),
                    Err(err) if is_image_limit_error(&err) => return ClipboardImageAttempt::InvalidPayload(err),
                    Err(err) => {
                        if first_decode_err.is_none() {
                            first_decode_err = Some(err);
                        }
                    }
                }
            }
            Err(BoundedCommandError::OutputTooLarge { limit, .. }) => {
                return ClipboardImageAttempt::InvalidPayload(anyhow::anyhow!(
                    "clipboard image payload exceeds {limit} byte limit"
                ));
            }
            Err(BoundedCommandError::NonZero { stderr, .. }) if is_wl_paste_empty_error(&stderr) => continue,
            Err(err) => {
                if first_unavailable_err.is_none() {
                    first_unavailable_err = Some(anyhow::anyhow!("Wayland clipboard: {err}"));
                }
            }
        }
    }

    if let Some(err) = first_decode_err {
        return ClipboardImageAttempt::InvalidPayload(err);
    }
    if let Some(err) = first_unavailable_err {
        return ClipboardImageAttempt::Unavailable(err);
    }
    ClipboardImageAttempt::NoImage
}

#[cfg(any(target_os = "linux", test))]
fn read_wsl_clipboard_image_with<F>(mut run_cmd: F, fallback_exe_exists: bool, max_dim: u32) -> ClipboardImageAttempt
where
    F: FnMut(&str, &[&str], std::time::Duration, usize) -> Result<Vec<u8>, crate::clipboard::BoundedCommandError>,
{
    use crate::clipboard::BoundedCommandError;

    let args = ["-NoProfile", "-NonInteractive", "-Sta", "-Command", WSL_POWERSHELL_IMAGE_SCRIPT];
    let result = crate::clipboard::run_with_wsl_powershell_fallback(fallback_exe_exists, |exe| {
        run_cmd(exe, &args, WSL_POWERSHELL_IMAGE_TIMEOUT, MAX_INPUT_BYTES)
    });

    match result {
        Ok(bytes) if bytes.is_empty() => ClipboardImageAttempt::NoImage,
        Ok(bytes) => match load_bytes(&bytes, max_dim) {
            Ok(encoded) => ClipboardImageAttempt::Image(encoded),
            Err(err) => ClipboardImageAttempt::InvalidPayload(err),
        },
        Err(BoundedCommandError::OutputTooLarge { limit, .. }) => {
            ClipboardImageAttempt::InvalidPayload(anyhow::anyhow!("clipboard image payload exceeds {limit} byte limit"))
        }
        Err(BoundedCommandError::NonZero { code: Some(2), .. }) => ClipboardImageAttempt::InvalidPayload(
            anyhow::anyhow!("clipboard image payload exceeds {MAX_INPUT_BYTES} byte limit"),
        ),
        Err(BoundedCommandError::NonZero { code: Some(3), .. }) => {
            ClipboardImageAttempt::InvalidPayload(anyhow::anyhow!(
                "clipboard image dimensions exceed {MAX_IMAGE_DIM}x{MAX_IMAGE_DIM} / {MAX_DECODED_PIXELS} pixel limit"
            ))
        }
        Err(err) => ClipboardImageAttempt::Unavailable(anyhow::anyhow!("WSL clipboard: {err}")),
    }
}

#[cfg(any(target_os = "linux", test))]
fn read_linux_clipboard_image(
    env: LinuxClipboardEnv,
    read_wayland: impl FnOnce() -> ClipboardImageAttempt,
    read_arboard: impl FnOnce() -> ClipboardImageAttempt,
    read_wsl: impl FnOnce() -> ClipboardImageAttempt,
) -> anyhow::Result<Option<Encoded>> {
    let mut saw_no_image = false;
    let mut last_err: Option<anyhow::Error> = None;

    if env.wayland_display {
        match read_wayland() {
            ClipboardImageAttempt::Image(encoded) => return Ok(Some(encoded)),
            ClipboardImageAttempt::InvalidPayload(err) => return Err(err),
            ClipboardImageAttempt::NoImage => {
                if !env.wsl {
                    return Ok(None);
                }
                saw_no_image = true;
            }
            ClipboardImageAttempt::Unavailable(err) => {
                last_err = Some(err);
            }
        }
    }

    let try_arboard = !saw_no_image && (env.wayland_display || env.x11_display || !env.wsl);
    if try_arboard {
        match read_arboard() {
            ClipboardImageAttempt::Image(encoded) => return Ok(Some(encoded)),
            ClipboardImageAttempt::InvalidPayload(err) => return Err(err),
            ClipboardImageAttempt::NoImage => {
                if !env.wsl {
                    return Ok(None);
                }
                saw_no_image = true;
            }
            ClipboardImageAttempt::Unavailable(err) => {
                if !env.wsl {
                    return Err(err);
                }
                if last_err.is_none() {
                    last_err = Some(err);
                }
            }
        }
    }

    if env.wsl {
        match read_wsl() {
            ClipboardImageAttempt::Image(encoded) => return Ok(Some(encoded)),
            ClipboardImageAttempt::InvalidPayload(err) => return Err(err),
            ClipboardImageAttempt::NoImage => return Ok(None),
            ClipboardImageAttempt::Unavailable(wsl_err) => {
                if saw_no_image {
                    return Ok(None);
                }
                return match last_err {
                    Some(native_err) => Err(anyhow::anyhow!("{native_err}; {wsl_err}")),
                    None => Err(wsl_err),
                };
            }
        }
    }

    match last_err {
        Some(err) => Err(err),
        None => Ok(None),
    }
}

#[cfg(target_os = "linux")]
static WSL_NATIVE_IMAGE_READ: crate::clipboard::BoundedNativeSlot =
    crate::clipboard::BoundedNativeSlot::new("native clipboard read", "mare-wsl-clipboard-image");

#[cfg(target_os = "linux")]
fn read_arboard_linux_attempt(wsl: bool, max_dim: u32) -> ClipboardImageAttempt {
    let image_res = if wsl {
        match WSL_NATIVE_IMAGE_READ.run_with_timeout(crate::clipboard::WSL_NATIVE_INIT_TIMEOUT, || {
            let mut cb =
                arboard::Clipboard::new().map_err(|e| crate::clipboard::format_arboard_error(&e, true).to_string())?;
            Ok(cb.get_image())
        }) {
            Ok(res) => res,
            Err(err) => return ClipboardImageAttempt::Unavailable(anyhow::anyhow!(err)),
        }
    } else {
        let mut cb = match arboard::Clipboard::new() {
            Ok(cb) => cb,
            Err(err) => return ClipboardImageAttempt::Unavailable(crate::clipboard::format_arboard_error(&err, true)),
        };
        cb.get_image()
    };

    match image_res {
        Ok(img) => match encode_clipboard_rgba(img, max_dim) {
            Ok(encoded) => ClipboardImageAttempt::Image(encoded),
            Err(err) => ClipboardImageAttempt::InvalidPayload(err),
        },
        Err(arboard::Error::ContentNotAvailable) => ClipboardImageAttempt::NoImage,
        Err(err) => ClipboardImageAttempt::Unavailable(crate::clipboard::format_arboard_error(&err, false)),
    }
}

#[cfg(target_os = "linux")]
fn from_linux_clipboard(max_dim: u32) -> anyhow::Result<Option<Encoded>> {
    let env = LinuxClipboardEnv::detect();
    read_linux_clipboard_image(
        env,
        || read_wayland_clipboard_image_with(crate::clipboard::run_command_bytes_bounded, max_dim),
        || read_arboard_linux_attempt(env.wsl, max_dim),
        || {
            read_wsl_clipboard_image_with(
                crate::clipboard::run_command_bytes_bounded,
                Path::new(crate::clipboard::WSL_POWERSHELL_FALLBACK_EXE).is_file(),
                max_dim,
            )
        },
    )
}

#[cfg(any(target_os = "macos", test))]
fn is_macos_file_pasteboard_type(uti: &str) -> bool {
    let lower = uti.to_ascii_lowercase();
    lower == "public.file-url" || lower == "nsfilenamespboardtype" || lower.starts_with("com.apple.finder.")
}

#[cfg(any(target_os = "macos", test))]
fn parse_file_url_path(raw: &str) -> Option<std::path::PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(url) = url::Url::parse(trimmed)
        && url.scheme() == "file"
    {
        return url.to_file_path().ok();
    }
    let path = Path::new(trimmed);
    path.is_absolute().then(|| path.to_path_buf())
}

#[cfg(any(target_os = "macos", test))]
fn load_first_clipboard_image_file(paths: &[std::path::PathBuf], max_dim: u32) -> anyhow::Result<Option<Encoded>> {
    for path in paths {
        if !is_image_path(path) {
            continue;
        }
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => continue,
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        }
        return Ok(Some(load_path(path, max_dim)?));
    }
    Ok(None)
}

#[cfg(any(target_os = "macos", test))]
fn decode_mac_pasteboard_bytes(
    png_bytes: Option<&[u8]>,
    jpeg_bytes: Option<&[u8]>,
    max_dim: u32,
) -> anyhow::Result<Option<Encoded>> {
    if let Some(bytes) = png_bytes.filter(|b| !b.is_empty()) {
        return Ok(Some(load_bytes(bytes, max_dim)?));
    }
    if let Some(bytes) = jpeg_bytes.filter(|b| !b.is_empty()) {
        return Ok(Some(load_bytes(bytes, max_dim)?));
    }
    Ok(None)
}

#[cfg(any(target_os = "macos", test))]
#[derive(Default)]
struct MacNativeBytes {
    png_bytes: Option<Vec<u8>>,
    jpeg_bytes: Option<Vec<u8>>,
    oversized_bytes: Option<usize>,
}

#[cfg(any(target_os = "macos", test))]
impl MacNativeBytes {
    #[cfg(test)]
    fn from_bytes(png_bytes: Option<Vec<u8>>, jpeg_bytes: Option<Vec<u8>>) -> Self {
        Self { png_bytes, jpeg_bytes, oversized_bytes: None }
    }

    fn has_bytes(&self) -> bool {
        self.png_bytes.as_deref().is_some_and(|b| !b.is_empty())
            || self.jpeg_bytes.as_deref().is_some_and(|b| !b.is_empty())
    }
}

#[cfg(any(target_os = "macos", test))]
trait MacNativeSource {
    fn visit_png(&self, visit: impl FnOnce(usize, &dyn Fn() -> Vec<u8>));
    fn visit_jpeg(&self, visit: impl FnOnce(usize, &dyn Fn() -> Vec<u8>));
}

#[cfg(any(target_os = "macos", test))]
fn try_fill_native_slot(
    slot: &mut Option<Vec<u8>>,
    oversized_bytes: &mut Option<usize>,
    len: usize,
    copy: &dyn Fn() -> Vec<u8>,
) {
    if slot.is_some() || len == 0 {
        return;
    }
    if len > MAX_INPUT_BYTES {
        *oversized_bytes = (*oversized_bytes).or(Some(len));
        return;
    }
    *slot = Some(copy());
}

#[cfg(any(target_os = "macos", test))]
fn visit_native_pair(out: &mut MacNativeBytes, src: &impl MacNativeSource) {
    if out.png_bytes.is_none() {
        src.visit_png(|len, copy| try_fill_native_slot(&mut out.png_bytes, &mut out.oversized_bytes, len, copy));
    }
    if out.jpeg_bytes.is_none() {
        src.visit_jpeg(|len, copy| try_fill_native_slot(&mut out.jpeg_bytes, &mut out.oversized_bytes, len, copy));
    }
}

#[cfg(test)]
fn collect_bounded_mac_native_bytes<I: MacNativeSource, B: MacNativeSource>(
    items: impl IntoIterator<Item = I>,
    board: Option<&B>,
) -> MacNativeBytes {
    let mut out = MacNativeBytes::default();
    for item in items {
        if out.collect_item(&item) {
            break;
        }
    }
    if let Some(board) = board {
        visit_native_pair(&mut out, board);
    }
    out
}

#[cfg(any(target_os = "macos", test))]
impl MacNativeBytes {
    fn collect_item(&mut self, src: &impl MacNativeSource) -> bool {
        visit_native_pair(self, src);
        self.png_bytes.is_some()
    }
}

#[cfg(any(target_os = "macos", test))]
struct MacPasteboardRaw<'a> {
    has_file_types: bool,
    file_paths: Vec<std::path::PathBuf>,
    native: MacNativeBytes,
    arboard_res: Result<arboard::ImageData<'a>, arboard::Error>,
}

/// Read raw pasteboard sources in precedence order, skipping lower-priority readers
/// once file entries or native PNG/JPEG bytes (including oversized native candidates) are present.
#[cfg(any(target_os = "macos", test))]
fn collect_mac_pasteboard_raw<'a, S>(
    state: &mut S,
    read_files: impl FnOnce(&mut S) -> (bool, Vec<std::path::PathBuf>),
    read_native: impl FnOnce() -> MacNativeBytes,
    read_arboard: impl FnOnce(&mut S) -> Result<arboard::ImageData<'a>, arboard::Error>,
) -> MacPasteboardRaw<'a> {
    let (has_file_types, file_paths) = read_files(state);
    if has_file_types || !file_paths.is_empty() {
        return MacPasteboardRaw {
            has_file_types,
            file_paths,
            native: MacNativeBytes::default(),
            arboard_res: Err(arboard::Error::ContentNotAvailable),
        };
    }
    let native = read_native();
    let has_native = native.has_bytes() || native.oversized_bytes.is_some();
    let arboard_res = if has_native { Err(arboard::Error::ContentNotAvailable) } else { read_arboard(state) };
    MacPasteboardRaw { has_file_types, file_paths, native, arboard_res }
}

#[cfg(any(target_os = "macos", test))]
fn resolve_mac_pasteboard_raw(raw: MacPasteboardRaw<'_>, max_dim: u32) -> anyhow::Result<Option<Encoded>> {
    // 1. Copied files take precedence over Finder's icon/preview TIFF, and a file-like pasteboard
    // with no supported image file must not fall back to a Finder file-icon preview.
    if let Some(loaded) = load_first_clipboard_image_file(&raw.file_paths, max_dim)? {
        return Ok(Some(loaded));
    }
    if raw.has_file_types || !raw.file_paths.is_empty() {
        return Ok(None);
    }

    // 2. Prefer native PNG/JPEG pasteboard representations via Mare's bounded loader before
    // falling back to arboard's TIFF-only reader.
    if let Some(img) =
        decode_mac_pasteboard_bytes(raw.native.png_bytes.as_deref(), raw.native.jpeg_bytes.as_deref(), max_dim)?
    {
        return Ok(Some(img));
    }
    if let Some(len) = raw.native.oversized_bytes {
        anyhow::bail!("image payload ({len} bytes) exceeds {MAX_INPUT_BYTES} byte limit");
    }

    // 3. Fall back to arboard (TIFF / NSImage) when native PNG/JPEG is absent.
    clipboard_image(raw.arboard_res, max_dim)
}

#[cfg(test)]
fn read_mac_pasteboard_image<'a>(
    read_files: impl FnOnce() -> (bool, Vec<std::path::PathBuf>),
    read_native: impl FnOnce() -> MacNativeBytes,
    read_arboard: impl FnOnce() -> Result<arboard::ImageData<'a>, arboard::Error>,
    max_dim: u32,
) -> anyhow::Result<Option<Encoded>> {
    let mut state = ();
    resolve_mac_pasteboard_raw(
        collect_mac_pasteboard_raw(&mut state, |_| read_files(), read_native, |_| read_arboard()),
        max_dim,
    )
}

#[cfg(target_os = "macos")]
fn general_pasteboard() -> Option<objc2::rc::Retained<objc2_app_kit::NSPasteboard>> {
    use objc2::{ClassType, msg_send};
    use objc2_app_kit::NSPasteboard;
    // SAFETY: `generalPasteboard` returns an `NSPasteboard` (or nil in restricted daemons).
    unsafe { msg_send![NSPasteboard::class(), generalPasteboard] }
}

#[cfg(target_os = "macos")]
fn macos_pasteboard_files_on(
    pb: &objc2_app_kit::NSPasteboard,
    mut arboard_paths: Vec<std::path::PathBuf>,
) -> (bool, Vec<std::path::PathBuf>) {
    use objc2::rc::autoreleasepool;
    use objc2_foundation::{NSArray, NSString, ns_string};

    autoreleasepool(|_| {
        let mut file_like =
            pb.types().is_some_and(|types| types.iter().any(|t| is_macos_file_pasteboard_type(&t.to_string())));
        if !file_like && let Some(items) = pb.pasteboardItems() {
            file_like =
                items.iter().any(|item| item.types().iter().any(|t| is_macos_file_pasteboard_type(&t.to_string())));
        }

        // `arboard::Get::file_list()` already queries `NSURL` (`NSPasteboardURLReadingFileURLsOnlyKey`);
        // only fall back to legacy `NSFilenamesPboardType` and `public.file-url` strings when empty.
        if arboard_paths.is_empty()
            && let Some(plist) = pb.propertyListForType(ns_string!("NSFilenamesPboardType"))
        {
            match plist.downcast::<NSArray>() {
                Ok(arr) => {
                    for elem in arr.iter() {
                        if let Ok(s) = elem.downcast::<NSString>()
                            && let Some(p) = parse_file_url_path(&s.to_string())
                        {
                            arboard_paths.push(p);
                        }
                    }
                }
                Err(plist) => {
                    if let Ok(s) = plist.downcast::<NSString>()
                        && let Some(p) = parse_file_url_path(&s.to_string())
                    {
                        arboard_paths.push(p);
                    }
                }
            }
        }

        if arboard_paths.is_empty()
            && let Some(items) = pb.pasteboardItems()
        {
            let file_url_type = ns_string!("public.file-url");
            for item in items.iter() {
                if let Some(raw) = item.stringForType(file_url_type) {
                    for line in raw.to_string().lines() {
                        if let Some(p) = parse_file_url_path(line) {
                            arboard_paths.push(p);
                        }
                    }
                }
            }
        }

        (file_like || !arboard_paths.is_empty(), arboard_paths)
    })
}

#[cfg(target_os = "macos")]
fn macos_pasteboard_files(cb: &mut arboard::Clipboard) -> (bool, Vec<std::path::PathBuf>) {
    let arboard_paths = cb.get().file_list().unwrap_or_default();
    let Some(pb) = general_pasteboard() else {
        return (!arboard_paths.is_empty(), arboard_paths);
    };
    macos_pasteboard_files_on(&pb, arboard_paths)
}

#[cfg(target_os = "macos")]
struct MacPasteboardNsItem<'a> {
    item: &'a objc2_app_kit::NSPasteboardItem,
    png_uti: &'a objc2_foundation::NSString,
    jpeg_uti: &'a objc2_foundation::NSString,
}

#[cfg(target_os = "macos")]
impl MacNativeSource for MacPasteboardNsItem<'_> {
    fn visit_png(&self, visit: impl FnOnce(usize, &dyn Fn() -> Vec<u8>)) {
        if let Some(data) = self.item.dataForType(self.png_uti) {
            visit(data.len(), &|| data.to_vec());
        }
    }

    fn visit_jpeg(&self, visit: impl FnOnce(usize, &dyn Fn() -> Vec<u8>)) {
        if let Some(data) = self.item.dataForType(self.jpeg_uti) {
            visit(data.len(), &|| data.to_vec());
        }
    }
}

#[cfg(target_os = "macos")]
struct MacPasteboardNsBoard<'a> {
    pb: &'a objc2_app_kit::NSPasteboard,
    png_uti: &'a objc2_foundation::NSString,
    jpeg_uti: &'a objc2_foundation::NSString,
}

#[cfg(target_os = "macos")]
impl MacNativeSource for MacPasteboardNsBoard<'_> {
    fn visit_png(&self, visit: impl FnOnce(usize, &dyn Fn() -> Vec<u8>)) {
        if let Some(data) = self.pb.dataForType(self.png_uti) {
            visit(data.len(), &|| data.to_vec());
        }
    }

    fn visit_jpeg(&self, visit: impl FnOnce(usize, &dyn Fn() -> Vec<u8>)) {
        if let Some(data) = self.pb.dataForType(self.jpeg_uti) {
            visit(data.len(), &|| data.to_vec());
        }
    }
}

#[cfg(target_os = "macos")]
fn macos_pasteboard_image_bytes_on(pb: &objc2_app_kit::NSPasteboard) -> MacNativeBytes {
    use objc2::rc::autoreleasepool;
    use objc2_foundation::ns_string;

    autoreleasepool(|_| {
        let png_uti = ns_string!("public.png");
        let jpeg_uti = ns_string!("public.jpeg");
        let mut out = MacNativeBytes::default();
        if let Some(items) = pb.pasteboardItems() {
            for item in items.iter() {
                if out.collect_item(&MacPasteboardNsItem { item: &*item, png_uti, jpeg_uti }) {
                    break;
                }
            }
        }
        visit_native_pair(&mut out, &MacPasteboardNsBoard { pb, png_uti, jpeg_uti });
        out
    })
}

#[cfg(target_os = "macos")]
fn macos_pasteboard_image_bytes() -> MacNativeBytes {
    let Some(pb) = general_pasteboard() else {
        return MacNativeBytes::default();
    };
    macos_pasteboard_image_bytes_on(&pb)
}

fn encode_clipboard_rgba(img: arboard::ImageData<'_>, max_dim: u32) -> anyhow::Result<Encoded> {
    let width = u32::try_from(img.width).map_err(|_| anyhow::anyhow!("invalid clipboard image dimensions"))?;
    let height = u32::try_from(img.height).map_err(|_| anyhow::anyhow!("invalid clipboard image dimensions"))?;
    if width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
        anyhow::bail!("image dimensions {width}x{height} exceed {MAX_IMAGE_DIM} dimension limit");
    }
    if (width as u64) * (height as u64) > MAX_DECODED_PIXELS {
        anyhow::bail!("image dimensions {width}x{height} exceed {MAX_DECODED_PIXELS} pixel limit");
    }
    let rgba = image::RgbaImage::from_raw(width, height, img.bytes.into_owned())
        .ok_or_else(|| anyhow::anyhow!("invalid clipboard image"))?;
    encode(DynamicImage::ImageRgba8(rgba), max_dim)
}

#[cfg(any(not(target_os = "linux"), test))]
fn clipboard_image(
    result: Result<arboard::ImageData<'_>, arboard::Error>,
    max_dim: u32,
) -> anyhow::Result<Option<Encoded>> {
    let img = match result {
        Ok(img) => img,
        Err(arboard::Error::ContentNotAvailable) => return Ok(None),
        Err(err) => return Err(crate::clipboard::format_arboard_error(&err, false)),
    };
    Ok(Some(encode_clipboard_rgba(img, max_dim)?))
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

fn clipboard_values(lua: &Lua, result: anyhow::Result<Option<Encoded>>) -> mlua::Result<MultiValue> {
    match result {
        Ok(Some(image)) => Ok(MultiValue::from_vec(vec![Value::Table(to_table(lua, image)?)])),
        Ok(None) => Ok(MultiValue::from_vec(vec![Value::Nil])),
        Err(err) => nil_err(lua, err),
    }
}

pub fn install(lua: &Lua, mare: &Table, cwd: std::path::PathBuf) -> mlua::Result<()> {
    use mare_shared::lua::reg;
    let t = lua.create_table()?;
    // load(path, {max_dim=2000}) -> {type="image", data, mime, width, height} | nil, err  (async)
    reg::set_async_fn(lua, &t, "mare.image", "load", move |lua, (path, opts): (String, Option<Table>)| {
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
    })?;
    // clipboard({max_dim}) -> image | nil  (async)
    reg::set_async_fn(lua, &t, "mare.image", "clipboard", |lua, opts: Option<Table>| async move {
        let max = opts.and_then(|o| o.get::<Option<u32>>("max_dim").ok().flatten()).unwrap_or(2000);
        clipboard_values(
            &lua,
            tokio::task::spawn_blocking(move || from_clipboard(max)).await.unwrap_or_else(|e| Err(e.into())),
        )
    })?;
    reg::set_sync_fn(lua, &t, "mare.image", "is_image", |_, p: String| Ok(is_image_path(Path::new(&p))))?;
    // to_png(base64_data) -> { mime = "image/png" | "image/jpeg", data = base64 } | nil, err  (async)
    reg::set_async_fn(lua, &t, "mare.image", "to_png", |lua, data_b64: String| async move {
        let trimmed_len = data_b64.trim().len();
        // Reject obviously oversized base64 strings before decoding (~4/3 expansion).
        if trimmed_len > MAX_INPUT_BYTES.div_ceil(3) * 4 + 4 {
            return nil_err(&lua, format!("image payload exceeds {MAX_INPUT_BYTES} byte limit"));
        }
        let bytes = match STANDARD.decode(data_b64.trim()) {
            Ok(b) => b,
            Err(e) => return nil_err(&lua, e),
        };
        match tokio::task::spawn_blocking(move || load_bytes(&bytes, DEFAULT_MAX_DIM)).await {
            Ok(Ok(enc)) => {
                let out = lua.create_table()?;
                out.set("mime", enc.mime)?;
                out.set("data", enc.data)?;
                Ok(MultiValue::from_vec(vec![Value::Table(out)]))
            }
            Ok(Err(e)) => nil_err(&lua, e),
            Err(e) => nil_err(&lua, e),
        }
    })?;
    // validate(base64_data) -> { mime, data } | nil, err (async)
    reg::set_async_fn(lua, &t, "mare.image", "validate", |lua, data_b64: String| async move {
        match tokio::task::spawn_blocking(move || validate_base64(&data_b64)).await {
            Ok(Ok(img)) => {
                let out = lua.create_table()?;
                out.set("mime", img.mime)?;
                out.set("data", img.data)?;
                Ok(MultiValue::from_vec(vec![Value::Table(out)]))
            }
            Ok(Err(e)) => nil_err(&lua, e),
            Err(e) => nil_err(&lua, e),
        }
    })?;
    mare.set("image", t)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};

    #[test]
    fn clipboard_no_image_is_empty_but_real_errors_propagate() {
        assert!(clipboard_image(Err(arboard::Error::ContentNotAvailable), 2000).unwrap().is_none());
        assert!(clipboard_image(Err(arboard::Error::ClipboardOccupied), 2000).is_err());
        let over_pixel = arboard::ImageData { width: 4500, height: 4500, bytes: std::borrow::Cow::Borrowed(&[]) };
        let err = clipboard_image(Ok(over_pixel), 2000).err().expect("over-pixel image must fail");
        assert!(err.to_string().contains("pixel limit"), "{err}");
    }

    #[test]
    fn clipboard_lua_result_reports_real_errors() {
        let lua = Lua::new();
        let empty = clipboard_values(&lua, Ok(None)).unwrap();
        assert!(empty.front().unwrap().is_nil() && empty.get(1).is_none());
        let error = clipboard_values(&lua, Err(anyhow::anyhow!("clipboard failure"))).unwrap();
        assert!(error.front().unwrap().is_nil());
        assert!(
            matches!(error.get(1), Some(Value::String(message)) if message.to_string_lossy().contains("clipboard failure"))
        );
    }

    fn encode_rgba_png_b64(width: u32, height: u32, noisy: bool) -> String {
        let mut raw = vec![0u8; (width as usize) * (height as usize) * 4];
        if noisy {
            // Smooth per-pixel gradients inside 8x8 blocks: default PNG exceeds 1.5 MiB and triggers
            // JPEG fallback, while JPEG compresses the aligned 8x8 ramps well under 1.5 MiB.
            for (idx, chunk) in raw.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let x = (idx as u32) % width;
                let y = (idx as u32) / width;
                let bx = x / 8;
                let by = y / 8;
                let h = (bx.wrapping_mul(73_856_093) ^ by.wrapping_mul(19_349_663)).wrapping_mul(83_492_791);
                let base_r = h & 0x7f;
                let base_g = (h >> 8) & 0x7f;
                let base_b = (h >> 16) & 0x7f;
                chunk[0] = (base_r + ((x % 8) * 14) + ((y % 8) * 3)) as u8;
                chunk[1] = (base_g + ((y % 8) * 14) + ((x % 8) * 3)) as u8;
                chunk[2] = (base_b + ((x + y) % 16) * 7) as u8;
                chunk[3] = 255;
            }
        }
        let mut out = Vec::new();
        PngEncoder::new_with_quality(&mut out, CompressionType::Fast, PngFilter::NoFilter)
            .write_image(&raw, width, height, image::ExtendedColorType::Rgba8)
            .unwrap();
        STANDARD.encode(&out)
    }

    #[test]
    fn load_path_rejects_over_pixel_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.png");
        std::fs::write(&path, STANDARD.decode(encode_rgba_png_b64(4500, 4500, false)).unwrap()).unwrap();
        assert!(load_path(&path, 2000).is_err());
    }

    #[test]
    fn load_path_rejects_over_byte_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.png");
        std::fs::write(&path, STANDARD.decode(encode_rgba_png_b64(1, 1, false)).unwrap()).unwrap();
        std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(MAX_INPUT_BYTES as u64 + 1).unwrap();
        assert!(load_path(&path, 2000).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn load_path_rejects_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.png");
        std::fs::write(&path, STANDARD.decode(encode_rgba_png_b64(1, 1, false)).unwrap()).unwrap();
        assert!(load_path(&path, 2000).is_ok());
        let link = dir.path().join("link.png");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(load_path(&link, 2000).is_err());
    }

    #[tokio::test]
    async fn to_png_rejects_over_pixel_budget() {
        let b64 = encode_rgba_png_b64(4500, 4500, false);
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        install(&lua, &mare, std::env::temp_dir()).unwrap();
        lua.globals().set("mare", mare).unwrap();
        lua.globals().set("img_b64", b64).unwrap();
        let (val, err): (Value, Option<String>) =
            lua.load("return mare.image.to_png(img_b64)").eval_async().await.unwrap();
        assert!(val.is_nil(), "expected over-pixel image (> 4096x4096) to be rejected");
        assert!(err.is_some(), "expected error string explaining rejection");
    }

    #[tokio::test]
    async fn to_png_downscales_to_2000_and_switches_large_output_to_jpeg() {
        let wide_b64 = encode_rgba_png_b64(2400, 1200, false);
        let noisy_b64 = encode_rgba_png_b64(2000, 2000, true);
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        install(&lua, &mare, std::env::temp_dir()).unwrap();
        lua.globals().set("mare", mare).unwrap();
        lua.globals().set("wide_b64", wide_b64).unwrap();
        lua.globals().set("noisy_b64", noisy_b64).unwrap();

        let (wide_mime, wide_data): (String, String) = lua
            .load("local r = assert(mare.image.to_png(wide_b64)); return r.mime, r.data")
            .eval_async()
            .await
            .unwrap();
        assert_eq!(wide_mime, "image/png");
        let wide_img = image::load_from_memory(&STANDARD.decode(&wide_data).unwrap()).unwrap();
        assert_eq!((wide_img.width(), wide_img.height()), (2000, 1000));

        let (noisy_mime, noisy_data): (String, String) = lua
            .load("local r = assert(mare.image.to_png(noisy_b64)); return r.mime, r.data")
            .eval_async()
            .await
            .unwrap();
        assert_eq!(noisy_mime, "image/jpeg");
        let noisy_bytes = STANDARD.decode(&noisy_data).unwrap();
        assert!(noisy_bytes.len() <= 1_500_000);
        let noisy_img = image::load_from_memory(&noisy_bytes).unwrap();
        assert_eq!((noisy_img.width(), noisy_img.height()), (2000, 2000));
    }

    #[test]
    fn validate_base64_detects_format_and_rejects_corrupt_pixels() {
        let valid_b64 = encode_rgba_png_b64(4, 4, false);
        let validated = validate_base64(&format!("  {valid_b64}\n")).expect("valid PNG must pass validate_base64");
        assert_eq!(validated.mime, "image/png");
        assert_eq!(validated.data, valid_b64);

        // Keep PNG signature + valid IHDR (first 33 bytes), corrupt IDAT pixel bytes.
        let mut corrupt = STANDARD.decode(&valid_b64).unwrap();
        assert!(corrupt.len() > 45);
        for b in &mut corrupt[37..45] {
            *b ^= 0xff;
        }
        let corrupt_b64 = STANDARD.encode(&corrupt);
        assert!(
            validate_base64(&corrupt_b64).is_err(),
            "PNG with valid header/dimensions but corrupt pixel data must be rejected"
        );
        assert!(validate_base64("SGVsbG8=").is_err(), "non-image bytes must be rejected");
        assert!(validate_base64(&encode_rgba_png_b64(4500, 4500, false)).is_err(), "over-pixel PNG must be rejected");
    }

    #[test]
    fn repro_265_photographic_jpeg_not_expanded_to_larger_png() {
        let make_noisy_rgb = |width: u32, height: u32| {
            let mut rgb = image::RgbImage::new(width, height);
            for (x, y, px) in rgb.enumerate_pixels_mut() {
                let h = x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(2_246_822_519);
                let r = (((x * 3 + y * 5) ^ (h >> 16)) & 0xff) as u8;
                let g = (((x * 7 + y * 2) ^ (h >> 8)) & 0xff) as u8;
                let b = (((x * 11 + y * 13) ^ h) & 0xff) as u8;
                *px = image::Rgb([r, g, b]);
            }
            rgb
        };

        // 1. Low-quality JPEG already within max_dim and MAX_ENCODED_BYTES must reuse source bytes
        // directly instead of inflating through default-quality re-encoding.
        let low_q_rgb = make_noisy_rgb(480, 480);
        let low_q_jpeg = encode_jpeg(&low_q_rgb, 35).unwrap();
        let default_q_jpeg = encode_jpeg(&low_q_rgb, DEFAULT_JPEG_QUALITY).unwrap();
        assert!(
            low_q_jpeg.len() < default_q_jpeg.len(),
            "test precondition: low-quality JPEG ({}) must be smaller than default-quality re-encode ({})",
            low_q_jpeg.len(),
            default_q_jpeg.len()
        );
        let encoded = load_bytes(&low_q_jpeg, 2000).unwrap();
        let out_bytes = STANDARD.decode(&encoded.data).unwrap();
        assert_eq!(encoded.mime, "image/jpeg");
        assert_eq!(
            out_bytes, low_q_jpeg,
            "already-fitting JPEG must preserve source bytes without re-encoding inflation"
        );

        // 2. Oversized photographic JPEG that requires downscaling must encode as smaller JPEG,
        // never expanding to a much larger PNG.
        let big_rgb = make_noisy_rgb(1200, 900);
        let big_jpeg = encode_jpeg(&big_rgb, DEFAULT_JPEG_QUALITY).unwrap();
        let resized = load_bytes(&big_jpeg, 1000).unwrap();
        let resized_bytes = STANDARD.decode(&resized.data).unwrap();
        let mut resized_png = Vec::new();
        DynamicImage::ImageRgb8(big_rgb)
            .resize(1000, 1000, FilterType::Lanczos3)
            .write_to(&mut Cursor::new(&mut resized_png), ImageFormat::Png)
            .unwrap();
        assert_eq!(resized.mime, "image/jpeg");
        assert_eq!((resized.width, resized.height), (1000, 750));
        assert!(
            resized_bytes.len() < resized_png.len(),
            "downscaled opaque photo must choose JPEG ({}) over larger PNG ({})",
            resized_bytes.len(),
            resized_png.len()
        );
        assert!(resized_bytes.len() <= MAX_ENCODED_BYTES);
    }

    #[test]
    fn oversized_opaque_noisy_image_enforces_byte_limit() {
        // Construct a 2000x2000 high-frequency RGB noise image whose unscaled PNG and JPEG
        // (even at the lowest quality step) exceed MAX_ENCODED_BYTES, forcing iterative downscaling.
        let mut rgb = image::RgbImage::new(2000, 2000);
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        for px in rgb.pixels_mut() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *px = image::Rgb([(state & 0xff) as u8, ((state >> 8) & 0xff) as u8, ((state >> 16) & 0xff) as u8]);
        }
        let default_jpeg = encode_jpeg(&rgb, DEFAULT_JPEG_QUALITY).unwrap();
        assert!(
            default_jpeg.len() > MAX_ENCODED_BYTES,
            "test precondition: 2000x2000 noisy RGB default JPEG must exceed {MAX_ENCODED_BYTES} bytes (got {})",
            default_jpeg.len()
        );

        let encoded = encode(DynamicImage::ImageRgb8(rgb), 2000).unwrap();
        assert_eq!(encoded.mime, "image/jpeg");
        let out_bytes = STANDARD.decode(&encoded.data).unwrap();
        assert!(
            out_bytes.len() <= MAX_ENCODED_BYTES,
            "opaque noisy image must stay <= {MAX_ENCODED_BYTES} bytes (got {})",
            out_bytes.len()
        );
        let decoded = image::load_from_memory(&out_bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (encoded.width, encoded.height));
        assert!(
            encoded.width < 2000 && encoded.height < 2000,
            "opaque noisy image exceeding all quality steps must downscale below 2000x2000 (got {}x{})",
            encoded.width,
            encoded.height
        );
    }

    #[test]
    fn transparent_png_preserves_alpha_and_flat_opaque_stays_png() {
        // Noisy RGBA image with non-opaque alpha: must keep PNG so alpha is not lost.
        let mut rgba = image::RgbaImage::new(256, 256);
        for (x, y, px) in rgba.enumerate_pixels_mut() {
            let h = x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(2_246_822_519);
            let alpha = if (x + y) % 17 == 0 { 128 } else { 255 };
            *px = image::Rgba([((h >> 16) & 0xff) as u8, ((h >> 8) & 0xff) as u8, (h & 0xff) as u8, alpha]);
        }
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgba8(rgba).write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png).unwrap();
        let encoded_alpha = load_bytes(&png_bytes, 2000).unwrap();
        assert_eq!(encoded_alpha.mime, "image/png", "transparent input must preserve alpha as PNG");
        let decoded = image::load_from_memory(&STANDARD.decode(&encoded_alpha.data).unwrap()).unwrap();
        assert!(decoded.color().has_alpha(), "decoded output must retain alpha channel");
        assert_eq!(decoded.to_rgba8().get_pixel(0, 0).0[3], 128);

        // Flat opaque diagram: PNG compresses smaller than JPEG and stays lossless PNG.
        let flat = image::RgbImage::from_pixel(512, 512, image::Rgb([30, 40, 50]));
        let encoded_flat = encode(DynamicImage::ImageRgb8(flat), 2000).unwrap();
        assert_eq!(encoded_flat.mime, "image/png", "flat opaque image should pick smaller PNG");
    }

    #[test]
    fn oversized_transparent_png_preserves_alpha_within_byte_limit() {
        // Construct a noisy semi-transparent RGBA image whose unscaled PNG exceeds 1.5 MiB.
        let mut rgba = image::RgbaImage::new(1000, 1000);
        for (x, y, px) in rgba.enumerate_pixels_mut() {
            let h = x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(2_246_822_519) ^ (x.wrapping_mul(y));
            let alpha = 64 + ((h >> 24) & 0x7f) as u8;
            *px = image::Rgba([((h >> 16) & 0xff) as u8, ((h >> 8) & 0xff) as u8, (h & 0xff) as u8, alpha]);
        }
        let img = DynamicImage::ImageRgba8(rgba);
        let mut raw_png = Vec::new();
        img.write_to(&mut Cursor::new(&mut raw_png), ImageFormat::Png).unwrap();
        assert!(
            raw_png.len() > MAX_ENCODED_BYTES,
            "test precondition: raw semi-transparent PNG must exceed {MAX_ENCODED_BYTES} bytes (got {})",
            raw_png.len()
        );

        let encoded = encode(img, 2000).unwrap();
        assert_eq!(encoded.mime, "image/png", "oversized transparent PNG must never drop alpha to JPEG");
        let out_bytes = STANDARD.decode(&encoded.data).unwrap();
        assert!(
            out_bytes.len() <= MAX_ENCODED_BYTES,
            "downscaled transparent PNG must stay <= {MAX_ENCODED_BYTES} bytes (got {})",
            out_bytes.len()
        );
        let decoded = image::load_from_memory(&out_bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (encoded.width, encoded.height));
        assert!(decoded.color().has_alpha(), "decoded output must retain alpha channel");
        assert!(
            decoded.to_rgba8().pixels().any(|p| p.0[3] < u8::MAX),
            "decoded output must retain semi-transparent pixels"
        );
    }

    #[test]
    fn parse_file_url_path_decodes_file_urls_and_rejects_non_file_urls() {
        assert!(is_macos_file_pasteboard_type("public.file-url"));
        assert!(is_macos_file_pasteboard_type("NSFilenamesPboardType"));
        assert!(is_macos_file_pasteboard_type("com.apple.finder.noderef"));
        assert!(!is_macos_file_pasteboard_type("public.png"));
        assert!(!is_macos_file_pasteboard_type("public.url"));
        #[cfg(unix)]
        {
            assert_eq!(
                parse_file_url_path("file:///tmp/My%20Photo.png"),
                Some(std::path::PathBuf::from("/tmp/My Photo.png"))
            );
            assert_eq!(parse_file_url_path("/tmp/direct.png"), Some(std::path::PathBuf::from("/tmp/direct.png")));
        }
        #[cfg(windows)]
        {
            assert_eq!(
                parse_file_url_path("file:///C:/tmp/My%20Photo.png"),
                Some(std::path::PathBuf::from(r"C:\tmp\My Photo.png"))
            );
            assert_eq!(parse_file_url_path(r"C:\tmp\direct.png"), Some(std::path::PathBuf::from(r"C:\tmp\direct.png")));
        }
        assert_eq!(parse_file_url_path("https://example.com/a.png"), None);
        assert_eq!(parse_file_url_path("   "), None);
    }

    #[test]
    fn mac_pasteboard_fallback_prefers_copied_image_file_over_finder_preview_and_reuses_bounded_loader() {
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("photo.png");
        let photo_bytes = STANDARD.decode(encode_rgba_png_b64(10, 6, false)).unwrap();
        std::fs::write(&photo, &photo_bytes).unwrap();

        let notes = dir.path().join("notes.txt");
        std::fs::write(&notes, b"not an image").unwrap();

        let preview =
            || Ok(arboard::ImageData { width: 1, height: 1, bytes: std::borrow::Cow::Owned(vec![255, 0, 0, 255]) });

        // Copied image file takes precedence over Finder icon/preview TIFF (native and arboard readers are skipped).
        let encoded = read_mac_pasteboard_image(
            || (true, vec![photo.clone()]),
            || panic!("native image bytes should not be read when file URL succeeds"),
            || panic!("arboard TIFF reader should not run when file URL is present"),
            2000,
        )
        .unwrap()
        .expect("copied image file must load");
        assert_eq!((encoded.width, encoded.height, encoded.mime), (10, 6, "image/png"));

        // Multiple copied paths skip non-image files and load the supported image file.
        let mixed = read_mac_pasteboard_image(
            || (true, vec![notes.clone(), photo.clone()]),
            MacNativeBytes::default,
            preview,
            2000,
        )
        .unwrap()
        .expect("supported image after non-image file must load");
        assert_eq!((mixed.width, mixed.height), (10, 6));

        // Copied non-image file must NOT attach Finder's icon preview TIFF.
        let non_image =
            read_mac_pasteboard_image(|| (true, vec![notes]), MacNativeBytes::default, preview, 2000).unwrap();
        assert!(non_image.is_none(), "non-image file copy must not fall back to Finder icon preview");

        // File-like pasteboard with unreadable/missing file must NOT attach Finder preview.
        let missing = read_mac_pasteboard_image(
            || (true, vec![dir.path().join("missing.png")]),
            MacNativeBytes::default,
            preview,
            2000,
        )
        .unwrap();
        assert!(missing.is_none(), "file-like pasteboard with missing file must not consume preview");

        // Bounded loader enforces pixel budget on copied image files.
        let over_budget = dir.path().join("huge.png");
        std::fs::write(&over_budget, STANDARD.decode(encode_rgba_png_b64(4500, 4500, false)).unwrap()).unwrap();
        assert!(
            read_mac_pasteboard_image(|| (true, vec![over_budget]), MacNativeBytes::default, preview, 2000).is_err(),
            "oversized copied image file must be rejected by bounded loader"
        );

        // Symlink rejection from `load_path` / `open_no_follow` is preserved.
        #[cfg(unix)]
        {
            let link = dir.path().join("link.png");
            std::os::unix::fs::symlink(&photo, &link).unwrap();
            assert!(
                read_mac_pasteboard_image(|| (true, vec![link]), MacNativeBytes::default, preview, 2000).is_err(),
                "symlink image file URL must be rejected by load_path"
            );
        }
    }

    #[test]
    fn mac_pasteboard_fallback_prefers_native_png_and_jpeg_then_falls_back_to_arboard_tiff() {
        let png_bytes = STANDARD.decode(encode_rgba_png_b64(7, 5, false)).unwrap();

        // Native PNG is preferred directly through production read-order collection (without calling arboard TIFF reader).
        let from_png = read_mac_pasteboard_image(
            || (false, Vec::new()),
            || MacNativeBytes::from_bytes(Some(png_bytes.clone()), None),
            || panic!("arboard TIFF reader should not run when native public.png is present"),
            2000,
        )
        .unwrap()
        .expect("native PNG must succeed");
        assert_eq!((from_png.width, from_png.height, from_png.mime), (7, 5, "image/png"));

        // Native JPEG is preferred before arboard TIFF when PNG is absent.
        let mut jpeg_bytes = Vec::new();
        DynamicImage::ImageRgb8(image::RgbImage::from_pixel(9, 4, image::Rgb([10, 20, 30])))
            .write_to(&mut Cursor::new(&mut jpeg_bytes), ImageFormat::Jpeg)
            .unwrap();
        let from_jpeg = read_mac_pasteboard_image(
            || (false, Vec::new()),
            || MacNativeBytes::from_bytes(None, Some(jpeg_bytes.clone())),
            || panic!("arboard TIFF reader should not run when native public.jpeg is present"),
            2000,
        )
        .unwrap()
        .expect("native JPEG must succeed");
        assert_eq!((from_jpeg.width, from_jpeg.height, from_jpeg.mime), (9, 4, "image/jpeg"));

        // When native PNG/JPEG are absent, falls back to arboard TIFF reader.
        let from_tiff = read_mac_pasteboard_image(
            || (false, Vec::new()),
            MacNativeBytes::default,
            || Ok(arboard::ImageData { width: 3, height: 2, bytes: std::borrow::Cow::Owned(vec![42; 3 * 2 * 4]) }),
            2000,
        )
        .unwrap()
        .expect("arboard TIFF fallback must succeed");
        assert_eq!((from_tiff.width, from_tiff.height, from_tiff.mime), (3, 2, "image/png"));

        // Over-pixel-budget native PNG payload is rejected by bounded loader.
        let huge_png = STANDARD.decode(encode_rgba_png_b64(4500, 4500, false)).unwrap();
        assert!(
            read_mac_pasteboard_image(
                || (false, Vec::new()),
                || MacNativeBytes::from_bytes(Some(huge_png), None),
                || panic!("arboard TIFF reader should not run when oversized native PNG is present"),
                2000,
            )
            .is_err(),
            "oversized native PNG payload must be rejected"
        );

        // Oversized native payloads (> MAX_INPUT_BYTES) are rejected BEFORE copying to Rust memory,
        // while preserving format fallback when a compact secondary format is present.
        enum NativeEntry {
            Small(Vec<u8>),
            Oversized(usize),
        }
        struct FakeNativePair {
            png: Option<NativeEntry>,
            jpeg: Option<NativeEntry>,
        }
        impl MacNativeSource for FakeNativePair {
            fn visit_png(&self, visit: impl FnOnce(usize, &dyn Fn() -> Vec<u8>)) {
                match &self.png {
                    Some(NativeEntry::Small(b)) => visit(b.len(), &|| b.clone()),
                    Some(NativeEntry::Oversized(len)) => visit(*len, &|| panic!("must not copy oversized PNG")),
                    None => {}
                }
            }
            fn visit_jpeg(&self, visit: impl FnOnce(usize, &dyn Fn() -> Vec<u8>)) {
                match &self.jpeg {
                    Some(NativeEntry::Small(b)) => visit(b.len(), &|| b.clone()),
                    Some(NativeEntry::Oversized(len)) => visit(*len, &|| panic!("must not copy oversized JPEG")),
                    None => {}
                }
            }
        }

        // Case 1: item 1 has oversized PNG + compact JPEG; board has compact PNG? No, test item 1
        // oversized PNG falling back to compact JPEG without copying oversized PNG.
        let fallback_jpeg = read_mac_pasteboard_image(
            || (false, Vec::new()),
            || {
                collect_bounded_mac_native_bytes(
                    [FakeNativePair {
                        png: Some(NativeEntry::Oversized(MAX_INPUT_BYTES + 1)),
                        jpeg: Some(NativeEntry::Small(jpeg_bytes.clone())),
                    }],
                    Option::<&FakeNativePair>::None,
                )
            },
            || panic!("arboard TIFF reader should not run when native public.jpeg succeeds"),
            2000,
        )
        .unwrap()
        .expect("must fall back to compact JPEG without copying oversized PNG");
        assert_eq!((fallback_jpeg.width, fallback_jpeg.height, fallback_jpeg.mime), (9, 4, "image/jpeg"));

        // Case 2: both item-level and pasteboard-level PNG/JPEG exceed MAX_INPUT_BYTES ->
        // reject before copying OR touching arboard.
        let over_byte_budget = read_mac_pasteboard_image(
            || (false, Vec::new()),
            || {
                collect_bounded_mac_native_bytes(
                    [FakeNativePair {
                        png: Some(NativeEntry::Oversized(MAX_INPUT_BYTES + 128)),
                        jpeg: Some(NativeEntry::Oversized(MAX_INPUT_BYTES + 64)),
                    }],
                    Some(&FakeNativePair {
                        png: Some(NativeEntry::Oversized(MAX_INPUT_BYTES + 256)),
                        jpeg: Some(NativeEntry::Oversized(MAX_INPUT_BYTES + 512)),
                    }),
                )
            },
            || panic!("arboard TIFF reader should not run when oversized native payload is present"),
            2000,
        )
        .err()
        .expect("oversized native payload without fallback must fail");
        assert!(over_byte_budget.to_string().contains(&format!("{MAX_INPUT_BYTES} byte limit")), "{over_byte_budget}");

        // Real arboard errors propagate when native PNG/JPEG are absent.
        assert!(
            read_mac_pasteboard_image(
                || (false, Vec::new()),
                MacNativeBytes::default,
                || Err(arboard::Error::ClipboardOccupied),
                2000,
            )
            .is_err()
        );

        // Sequential `&mut S` access for `read_files` then `read_arboard` avoids double-`&mut` borrows.
        struct DummyClipboard(bool);
        fn dummy_files(cb: &mut DummyClipboard) -> (bool, Vec<std::path::PathBuf>) {
            cb.0 = true;
            (false, Vec::new())
        }
        fn dummy_get_image(cb: &mut DummyClipboard) -> Result<arboard::ImageData<'static>, arboard::Error> {
            assert!(cb.0);
            Ok(arboard::ImageData { width: 2, height: 2, bytes: std::borrow::Cow::Owned(vec![77; 2 * 2 * 4]) })
        }
        let mut dummy = DummyClipboard(false);
        let raw = collect_mac_pasteboard_raw(&mut dummy, dummy_files, MacNativeBytes::default, dummy_get_image);
        let from_stateful = resolve_mac_pasteboard_raw(raw, 2000).unwrap().unwrap();
        assert_eq!((from_stateful.width, from_stateful.height, from_stateful.mime), (2, 2, "image/png"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_pasteboard_unique_reads_png_only_and_file_urls() {
        use objc2::rc::autoreleasepool;
        use objc2::runtime::ProtocolObject;
        use objc2_app_kit::{NSPasteboard, NSPasteboardItem};
        use objc2_foundation::{NSArray, NSData, NSString, NSURL, ns_string};

        autoreleasepool(|_| {
            let pb = NSPasteboard::pasteboardWithUniqueName();

            // 1. PNG-only NSPasteboardItem (no TIFF).
            let png_bytes = STANDARD.decode(encode_rgba_png_b64(5, 3, false)).unwrap();
            let item = NSPasteboardItem::new();
            assert!(item.setData_forType(&NSData::with_bytes(&png_bytes), ns_string!("public.png")));
            pb.clearContents();
            assert!(pb.writeObjects(&NSArray::from_retained_slice(&[ProtocolObject::from_retained(item)])));
            let encoded = read_mac_pasteboard_image(
                || macos_pasteboard_files_on(&pb, Vec::new()),
                || macos_pasteboard_image_bytes_on(&pb),
                || Err(arboard::Error::ContentNotAvailable),
                2000,
            )
            .unwrap()
            .expect("PNG-only NSPasteboardItem must decode");
            assert_eq!((encoded.width, encoded.height, encoded.mime), (5, 3, "image/png"));

            // 2. Copied image file via NSURL (`public.file-url` string representation).
            let dir = tempfile::tempdir().unwrap();
            let pic = dir.path().join("finder pic.png");
            std::fs::write(&pic, STANDARD.decode(encode_rgba_png_b64(12, 8, false)).unwrap()).unwrap();
            let url = NSURL::fileURLWithPath(&NSString::from_str(pic.to_str().unwrap()));
            pb.clearContents();
            assert!(pb.writeObjects(&NSArray::from_retained_slice(&[ProtocolObject::from_retained(url)])));
            let loaded = read_mac_pasteboard_image(
                || macos_pasteboard_files_on(&pb, Vec::new()),
                || macos_pasteboard_image_bytes_on(&pb),
                || Err(arboard::Error::ContentNotAvailable),
                2000,
            )
            .unwrap()
            .expect("copied image file URL must load");
            assert_eq!((loaded.width, loaded.height), (12, 8));

            // 3. NSFilenamesPboardType property list fallback.
            pb.clearContents();
            let plist = NSArray::from_retained_slice(&[NSString::from_str(pic.to_str().unwrap())]);
            // SAFETY: `plist` is an NSArray<NSString>, the exact property list type for `NSFilenamesPboardType`.
            assert!(unsafe { pb.setPropertyList_forType(&plist, ns_string!("NSFilenamesPboardType")) });
            let (has_files, paths) = macos_pasteboard_files_on(&pb, Vec::new());
            assert!(has_files);
            let loaded_plist = load_first_clipboard_image_file(&paths, 2000).unwrap().unwrap();
            assert_eq!((loaded_plist.width, loaded_plist.height), (12, 8));
        });
    }

    #[cfg(target_os = "macos")]
    static GENERAL_PB_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(target_os = "macos")]
    struct GeneralPasteboardClearGuard;

    #[cfg(target_os = "macos")]
    impl Drop for GeneralPasteboardClearGuard {
        fn drop(&mut self) {
            objc2::rc::autoreleasepool(|_| {
                objc2_app_kit::NSPasteboard::generalPasteboard().clearContents();
            });
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_general_pasteboard_from_clipboard_loads_image_file_url_and_rejects_symlink() {
        use objc2::rc::autoreleasepool;
        use objc2::runtime::ProtocolObject;
        use objc2_app_kit::NSPasteboard;
        use objc2_foundation::{NSArray, NSString, NSURL};

        let _guard = GENERAL_PB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _clear = GeneralPasteboardClearGuard;

        let dir = tempfile::tempdir().unwrap();
        let pic = dir.path().join("copied.png");
        std::fs::write(&pic, STANDARD.decode(encode_rgba_png_b64(6, 4, false)).unwrap()).unwrap();
        let link = dir.path().join("symlink.png");
        std::os::unix::fs::symlink(&pic, &link).unwrap();

        autoreleasepool(|_| {
            let pb = NSPasteboard::generalPasteboard();

            pb.clearContents();
            let url = NSURL::fileURLWithPath(&NSString::from_str(pic.to_str().unwrap()));
            assert!(pb.writeObjects(&NSArray::from_retained_slice(&[ProtocolObject::from_retained(url)])));
            let img = from_clipboard(2000).unwrap().expect("copied PNG file URL must produce image");
            assert_eq!((img.width, img.height, img.mime), (6, 4, "image/png"));

            pb.clearContents();
            let link_url = NSURL::fileURLWithPath(&NSString::from_str(link.to_str().unwrap()));
            assert!(pb.writeObjects(&NSArray::from_retained_slice(&[ProtocolObject::from_retained(link_url)])));
            assert!(from_clipboard(2000).is_err(), "symlink file URL must be rejected");
        });
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_general_pasteboard_from_clipboard_suppresses_non_image_file_tiff_preview() {
        use objc2::rc::autoreleasepool;
        use objc2::runtime::ProtocolObject;
        use objc2_app_kit::{NSPasteboard, NSPasteboardItem};
        use objc2_foundation::{NSArray, NSData, NSString, NSURL, ns_string};

        let _guard = GENERAL_PB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _clear = GeneralPasteboardClearGuard;

        let dir = tempfile::tempdir().unwrap();
        let txt = dir.path().join("notes.txt");
        std::fs::write(&txt, b"plain text").unwrap();

        let mut tiff_bytes = Vec::new();
        DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 255])))
            .write_to(&mut Cursor::new(&mut tiff_bytes), ImageFormat::Tiff)
            .unwrap();

        autoreleasepool(|_| {
            let pb = NSPasteboard::generalPasteboard();
            let preview_item = NSPasteboardItem::new();
            let txt_url = NSURL::fileURLWithPath(&NSString::from_str(txt.to_str().unwrap()));
            assert!(preview_item.setString_forType(&txt_url.absoluteString().unwrap(), ns_string!("public.file-url")));
            assert!(preview_item.setData_forType(&NSData::with_bytes(&tiff_bytes), ns_string!("public.tiff")));
            pb.clearContents();
            assert!(pb.writeObjects(&NSArray::from_retained_slice(&[ProtocolObject::from_retained(preview_item)])));
            assert!(from_clipboard(2000).unwrap().is_none(), "non-image file URL must not fall back to TIFF preview");
        });
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_general_pasteboard_from_clipboard_loads_png_only_item() {
        use objc2::rc::autoreleasepool;
        use objc2::runtime::ProtocolObject;
        use objc2_app_kit::{NSPasteboard, NSPasteboardItem};
        use objc2_foundation::{NSArray, NSData, ns_string};

        let _guard = GENERAL_PB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _clear = GeneralPasteboardClearGuard;

        autoreleasepool(|_| {
            let pb = NSPasteboard::generalPasteboard();
            pb.clearContents();
            let png_item = NSPasteboardItem::new();
            let mut png_bytes = Vec::new();
            DynamicImage::ImageLuma8(image::GrayImage::from_pixel(4, 3, image::Luma([128])))
                .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
                .unwrap();
            assert!(png_item.setData_forType(&NSData::with_bytes(&png_bytes), ns_string!("public.png")));
            assert!(pb.writeObjects(&NSArray::from_retained_slice(&[ProtocolObject::from_retained(png_item)])));
            let png_only = from_clipboard(2000).unwrap().expect("PNG-only item must produce image");
            assert_eq!((png_only.width, png_only.height, png_only.mime), (4, 3, "image/png"));
            assert_eq!(
                png_only.data,
                STANDARD.encode(&png_bytes),
                "native public.png must be preserved directly without arboard TIFF/RGBA re-encoding"
            );
        });
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_general_pasteboard_from_clipboard_falls_back_to_tiff() {
        use objc2::rc::autoreleasepool;
        use objc2_app_kit::NSPasteboard;

        let _guard = GENERAL_PB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _clear = GeneralPasteboardClearGuard;

        autoreleasepool(|_| {
            NSPasteboard::generalPasteboard().clearContents();
            let mut cb = arboard::Clipboard::new().unwrap();
            cb.set_image(arboard::ImageData {
                width: 3,
                height: 2,
                bytes: std::borrow::Cow::Owned(vec![200; 3 * 2 * 4]),
            })
            .unwrap();
            let tiff_ctrl = from_clipboard(2000).unwrap().expect("TIFF clipboard image must decode");
            assert_eq!((tiff_ctrl.width, tiff_ctrl.height, tiff_ctrl.mime), (3, 2, "image/png"));
        });
    }

    #[test]
    fn wayland_mime_selection_prefers_supported_formats_and_handles_parameters() {
        let offered = "\
            text/plain;charset=utf-8\n\
            image/svg+xml\n\
            IMAGE/BMP\n\
            image/webp;foo=bar\n\
            image/jpeg\n\
            image/png;charset=binary\n\
            image/png\n";
        assert_eq!(
            select_wayland_image_mimes(offered),
            vec![
                "image/png;charset=binary".to_string(),
                "image/jpeg".to_string(),
                "image/webp;foo=bar".to_string(),
                "IMAGE/BMP".to_string(),
            ]
        );
        assert_eq!(select_wayland_image_mimes("image/gif\nimage/jpg\n"), vec!["image/jpg", "image/gif"]);
        assert!(select_wayland_image_mimes("text/plain;charset=utf-8\nUTF8_STRING\nimage/svg+xml\n").is_empty());

        assert!(is_wl_paste_empty_error("Nothing is copied"));
        assert!(is_wl_paste_empty_error("No selection"));
        assert!(is_wl_paste_empty_error("Clipboard content is not available as requested type"));
        assert!(is_wl_paste_empty_error("No suitable type of content copied"));
        assert!(!is_wl_paste_empty_error("Failed to connect to a compositor"));
    }

    #[test]
    fn wayland_reader_handles_supported_formats_fallbacks_and_limits() {
        use crate::clipboard::BoundedCommandError;

        let png_bytes = STANDARD.decode(encode_rgba_png_b64(5, 4, false)).unwrap();
        let mut jpeg_bytes = Vec::new();
        DynamicImage::ImageRgb8(image::RgbImage::from_pixel(7, 3, image::Rgb([10, 20, 30])))
            .write_to(&mut Cursor::new(&mut jpeg_bytes), ImageFormat::Jpeg)
            .unwrap();
        let mut webp_bytes = Vec::new();
        DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(6, 5, image::Rgba([40, 50, 60, 255])))
            .write_to(&mut Cursor::new(&mut webp_bytes), ImageFormat::WebP)
            .unwrap();
        let mut gif_bytes = Vec::new();
        DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(4, 3, image::Rgba([70, 80, 90, 255])))
            .write_to(&mut Cursor::new(&mut gif_bytes), ImageFormat::Gif)
            .unwrap();
        let mut bmp_bytes = Vec::new();
        DynamicImage::ImageRgb8(image::RgbImage::from_pixel(8, 2, image::Rgb([100, 110, 120])))
            .write_to(&mut Cursor::new(&mut bmp_bytes), ImageFormat::Bmp)
            .unwrap();

        // Direct PNG passthrough.
        let attempt = read_wayland_clipboard_image_with(
            |cmd, args, _, _| {
                assert_eq!(cmd, "wl-paste");
                match args {
                    ["--list-types"] => Ok(b"text/plain\nimage/png\nimage/jpeg\n".to_vec()),
                    ["--no-newline", "--type", "image/png"] => Ok(png_bytes.clone()),
                    other => panic!("unexpected wl-paste args: {other:?}"),
                }
            },
            2000,
        );
        let ClipboardImageAttempt::Image(enc) = attempt else { panic!("expected PNG image") };
        assert_eq!((enc.width, enc.height, enc.mime), (5, 4, "image/png"));
        assert_eq!(enc.data, STANDARD.encode(&png_bytes));

        // Direct JPEG passthrough when PNG returns empty / unavailable type race.
        let attempt = read_wayland_clipboard_image_with(
            |_, args, _, _| match args {
                ["--list-types"] => Ok(b"image/png\nimage/jpeg\n".to_vec()),
                ["--no-newline", "--type", "image/png"] => Err(BoundedCommandError::NonZero {
                    cmd: "wl-paste".into(),
                    code: Some(1),
                    stderr: "Clipboard content is not available as requested type".into(),
                }),
                ["--no-newline", "--type", "image/jpeg"] => Ok(jpeg_bytes.clone()),
                other => panic!("unexpected wl-paste args: {other:?}"),
            },
            2000,
        );
        let ClipboardImageAttempt::Image(enc) = attempt else { panic!("expected JPEG fallback image") };
        assert_eq!((enc.width, enc.height, enc.mime), (7, 3, "image/jpeg"));
        assert_eq!(enc.data, STANDARD.encode(&jpeg_bytes));

        // WebP, GIF, and BMP all decode and encode cleanly.
        for (mime, payload, want_dims) in
            [("image/webp", &webp_bytes, (6, 5)), ("image/gif", &gif_bytes, (4, 3)), ("image/bmp", &bmp_bytes, (8, 2))]
        {
            let list = format!("{mime}\n");
            let attempt = read_wayland_clipboard_image_with(
                |_, args, _, _| match args {
                    ["--list-types"] => Ok(list.as_bytes().to_vec()),
                    ["--no-newline", "--type", m] if *m == mime => Ok(payload.clone()),
                    other => panic!("unexpected args: {other:?}"),
                },
                2000,
            );
            let ClipboardImageAttempt::Image(enc) = attempt else {
                panic!("expected decoded image for {mime}");
            };
            assert_eq!((enc.width, enc.height), want_dims, "dimensions for {mime}");
            assert!(matches!(enc.mime, "image/png" | "image/jpeg"), "mime={}", enc.mime);
        }

        // Empty / text-only clipboard -> NoImage.
        assert!(matches!(
            read_wayland_clipboard_image_with(|_, _, _, _| Ok(b"text/plain;charset=utf-8\n".to_vec()), 2000),
            ClipboardImageAttempt::NoImage
        ));
        assert!(matches!(
            read_wayland_clipboard_image_with(
                |_, _, _, _| Err(BoundedCommandError::NonZero {
                    cmd: "wl-paste".into(),
                    code: Some(1),
                    stderr: "Nothing is copied".into(),
                }),
                2000,
            ),
            ClipboardImageAttempt::NoImage
        ));

        // Oversized stream and over-pixel PNG -> InvalidPayload (must not be masked).
        assert!(matches!(
            read_wayland_clipboard_image_with(
                |_, args, _, _| match args {
                    ["--list-types"] => Ok(b"image/png\n".to_vec()),
                    _ => Err(BoundedCommandError::OutputTooLarge { cmd: "wl-paste".into(), limit: MAX_INPUT_BYTES }),
                },
                2000,
            ),
            ClipboardImageAttempt::InvalidPayload(e) if e.to_string().contains("byte limit")
        ));
        let huge_png = STANDARD.decode(encode_rgba_png_b64(4500, 4500, false)).unwrap();
        assert!(matches!(
            read_wayland_clipboard_image_with(
                |_, args, _, _| match args {
                    ["--list-types"] => Ok(b"image/png\nimage/jpeg\n".to_vec()),
                    ["--no-newline", "--type", "image/png"] => Ok(huge_png.clone()),
                    other => panic!("must not try secondary MIME after pixel-limit rejection: {other:?}"),
                },
                2000,
            ),
            ClipboardImageAttempt::InvalidPayload(e) if e.to_string().contains("pixel limit")
        ));

        // Missing wl-paste, spawn/read error, or timeout -> Unavailable.
        assert!(matches!(
            read_wayland_clipboard_image_with(
                |_, _, _, _| Err(BoundedCommandError::NotFound("wl-paste not found".into())),
                2000,
            ),
            ClipboardImageAttempt::Unavailable(_)
        ));
        assert!(matches!(
            read_wayland_clipboard_image_with(
                |_, _, _, _| Err(BoundedCommandError::Spawn("failed to spawn wl-paste".into())),
                2000,
            ),
            ClipboardImageAttempt::Unavailable(_)
        ));
        assert!(matches!(
            read_wayland_clipboard_image_with(
                |_, _, _, _| Err(BoundedCommandError::TimedOut("wl-paste timed out".into())),
                2000,
            ),
            ClipboardImageAttempt::Unavailable(_)
        ));
    }

    #[test]
    fn wsl_reader_handles_png_empty_size_cap_fallback_exe_and_errors() {
        use crate::clipboard::BoundedCommandError;

        assert!(
            WSL_POWERSHELL_IMAGE_SCRIPT.contains(&MAX_INPUT_BYTES.to_string()),
            "PowerShell size limit must stay in sync with MAX_INPUT_BYTES"
        );
        assert!(
            WSL_POWERSHELL_IMAGE_SCRIPT.contains(&MAX_IMAGE_DIM.to_string())
                && WSL_POWERSHELL_IMAGE_SCRIPT.contains(&MAX_DECODED_PIXELS.to_string()),
            "PowerShell pre-transcode dimension/pixel limits must stay in sync with MAX_IMAGE_DIM/MAX_DECODED_PIXELS"
        );

        let png_bytes = STANDARD.decode(encode_rgba_png_b64(5, 3, false)).unwrap();

        // Standard powershell.exe success + verifies static flags (zero interpolation).
        let attempt = read_wsl_clipboard_image_with(
            |cmd, args, timeout, max_bytes| {
                assert_eq!(cmd, "powershell.exe");
                assert_eq!(args[..4], ["-NoProfile", "-NonInteractive", "-Sta", "-Command"]);
                assert_eq!(args[4], WSL_POWERSHELL_IMAGE_SCRIPT);
                assert_eq!(timeout, WSL_POWERSHELL_IMAGE_TIMEOUT);
                assert_eq!(max_bytes, MAX_INPUT_BYTES);
                Ok(png_bytes.clone())
            },
            false,
            2000,
        );
        let ClipboardImageAttempt::Image(enc) = attempt else { panic!("expected PNG image") };
        assert_eq!((enc.width, enc.height, enc.mime), (5, 3, "image/png"));

        // Empty stdout + exit 0 -> NoImage.
        assert!(matches!(
            read_wsl_clipboard_image_with(|_, _, _, _| Ok(Vec::new()), false, 2000),
            ClipboardImageAttempt::NoImage
        ));

        // Fallback to absolute WindowsPowerShell path when PATH omits Windows directories.
        let mut seen = Vec::new();
        let attempt = read_wsl_clipboard_image_with(
            |cmd, _, _, _| {
                seen.push(cmd.to_string());
                if cmd == "powershell.exe" {
                    Err(BoundedCommandError::NotFound("not on PATH".into()))
                } else {
                    Ok(png_bytes.clone())
                }
            },
            true,
            2000,
        );
        assert!(matches!(attempt, ClipboardImageAttempt::Image(_)));
        assert_eq!(seen, vec!["powershell.exe", crate::clipboard::WSL_POWERSHELL_FALLBACK_EXE]);

        // Exit code 2 (byte limit), exit code 3 (dimension/pixel limit), or OutputTooLarge -> InvalidPayload.
        assert!(matches!(
            read_wsl_clipboard_image_with(
                |_, _, _, _| Err(BoundedCommandError::NonZero {
                    cmd: "powershell.exe".into(),
                    code: Some(2),
                    stderr: String::new(),
                }),
                false,
                2000,
            ),
            ClipboardImageAttempt::InvalidPayload(e) if e.to_string().contains("byte limit")
        ));
        assert!(matches!(
            read_wsl_clipboard_image_with(
                |_, _, _, _| Err(BoundedCommandError::NonZero {
                    cmd: "powershell.exe".into(),
                    code: Some(3),
                    stderr: String::new(),
                }),
                false,
                2000,
            ),
            ClipboardImageAttempt::InvalidPayload(e) if e.to_string().contains("pixel limit")
        ));
        assert!(matches!(
            read_wsl_clipboard_image_with(
                |_, _, _, _| Err(BoundedCommandError::OutputTooLarge {
                    cmd: "powershell.exe".into(),
                    limit: MAX_INPUT_BYTES,
                }),
                false,
                2000,
            ),
            ClipboardImageAttempt::InvalidPayload(e) if e.to_string().contains("byte limit")
        ));

        // Corrupt bytes -> InvalidPayload.
        assert!(matches!(
            read_wsl_clipboard_image_with(|_, _, _, _| Ok(b"not-a-png".to_vec()), false, 2000),
            ClipboardImageAttempt::InvalidPayload(_)
        ));

        // Missing or timed-out PowerShell -> Unavailable.
        assert!(matches!(
            read_wsl_clipboard_image_with(
                |_, _, _, _| Err(BoundedCommandError::NotFound("missing".into())),
                false,
                2000,
            ),
            ClipboardImageAttempt::Unavailable(_)
        ));
        assert!(matches!(
            read_wsl_clipboard_image_with(
                |_, _, _, _| Err(BoundedCommandError::TimedOut("timed out".into())),
                false,
                2000,
            ),
            ClipboardImageAttempt::Unavailable(_)
        ));
    }

    #[test]
    fn bounded_native_slot_discards_late_timed_out_result_and_avoids_timeout_stacking() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        static TEST_SLOT: crate::clipboard::BoundedNativeSlot =
            crate::clipboard::BoundedNativeSlot::new("native clipboard read", "mare-test-wsl-clip-img");

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();

        // Call 1 times out while its worker is blocked on an unresponsive display.
        let err1 = TEST_SLOT
            .run_with_timeout(Duration::from_millis(60), move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
                let _ = done_tx.send(());
                Ok("stale-image-A")
            })
            .unwrap_err();
        assert!(err1.contains("timed out"), "{err1}");
        started_rx.recv_timeout(Duration::from_secs(2)).expect("worker 1 must have started");

        // Two concurrent callers while Worker 1 is still stuck must both time out within a single
        // timeout budget rather than stacking serially behind a held mutex.
        let t0 = Instant::now();
        let h1 =
            std::thread::spawn(|| TEST_SLOT.run_with_timeout(Duration::from_millis(80), || Ok("should-not-run-1")));
        let h2 =
            std::thread::spawn(|| TEST_SLOT.run_with_timeout(Duration::from_millis(80), || Ok("should-not-run-2")));
        assert!(h1.join().unwrap().unwrap_err().contains("timed out"));
        assert!(h2.join().unwrap().unwrap_err().contains("timed out"));
        assert!(
            t0.elapsed() < Duration::from_millis(400),
            "concurrent callers must not stack timeouts (elapsed={:?})",
            t0.elapsed()
        );

        // Release Worker 1 so it finishes late with "stale-image-A". Call 2 must NOT receive
        // "stale-image-A"; it must run a fresh read and return "fresh-image-B".
        release_tx.send(()).unwrap();
        done_rx.recv_timeout(Duration::from_secs(2)).expect("worker 1 must finish");
        let fresh = TEST_SLOT
            .run_with_timeout(Duration::from_secs(1), || Ok("fresh-image-B"))
            .expect("call 2 must succeed after slot frees");
        assert_eq!(fresh, "fresh-image-B");
    }

    #[test]
    fn linux_clipboard_fallback_matrix_covers_wayland_x11_wslg_and_headless_wsl() {
        let mk_img = |tag: &str| Encoded { data: tag.into(), mime: "image/png", width: 2, height: 2 };

        // 1. Native Wayland + wl-paste image -> skips arboard and wsl.
        let wayland_env = LinuxClipboardEnv { wayland_display: true, x11_display: true, wsl: false };
        let res = read_linux_clipboard_image(
            wayland_env,
            || ClipboardImageAttempt::Image(mk_img("wayland")),
            || panic!("arboard must not run when wl-paste succeeds"),
            || panic!("wsl must not run outside WSL"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(res.data, "wayland");

        // 2. Native Wayland + wl-paste NoImage -> Ok(None) without falling back to stale X11.
        let res = read_linux_clipboard_image(
            wayland_env,
            || ClipboardImageAttempt::NoImage,
            || panic!("native Wayland NoImage must not fall through to X11 arboard"),
            || panic!("wsl must not run outside WSL"),
        )
        .unwrap();
        assert!(res.is_none());

        // 3. Native Wayland + wl-paste Unavailable -> falls back to arboard (wayland-data-control / X11).
        let res = read_linux_clipboard_image(
            wayland_env,
            || ClipboardImageAttempt::Unavailable(anyhow::anyhow!("wl-paste not found")),
            || ClipboardImageAttempt::Image(mk_img("arboard")),
            || panic!("wsl must not run outside WSL"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(res.data, "arboard");

        // 4. Native Wayland + wl-paste InvalidPayload -> propagates Err without calling arboard.
        let err = read_linux_clipboard_image(
            wayland_env,
            || ClipboardImageAttempt::InvalidPayload(anyhow::anyhow!("byte limit")),
            || panic!("arboard must not mask invalid payload"),
            || panic!("wsl must not run outside WSL"),
        )
        .err()
        .expect("InvalidPayload must error");
        assert!(err.to_string().contains("byte limit"));

        // 5. Native X11 -> skips wl-paste and wsl, calls arboard.
        let x11_env = LinuxClipboardEnv { wayland_display: false, x11_display: true, wsl: false };
        let res = read_linux_clipboard_image(
            x11_env,
            || panic!("wl-paste must not run without WAYLAND_DISPLAY"),
            || ClipboardImageAttempt::Image(mk_img("x11")),
            || panic!("wsl must not run outside WSL"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(res.data, "x11");

        // 6. WSLg + Wayland NoImage -> skips arboard and falls back to WSL PowerShell.
        let wslg_env = LinuxClipboardEnv { wayland_display: true, x11_display: true, wsl: true };
        let res = read_linux_clipboard_image(
            wslg_env,
            || ClipboardImageAttempt::NoImage,
            || panic!("WSLg should skip arboard once wl-paste already reported NoImage"),
            || ClipboardImageAttempt::Image(mk_img("windows")),
        )
        .unwrap()
        .unwrap();
        assert_eq!(res.data, "windows");

        // 7. WSLg + Wayland Unavailable + arboard Unavailable -> falls back to WSL PowerShell.
        let res = read_linux_clipboard_image(
            wslg_env,
            || ClipboardImageAttempt::Unavailable(anyhow::anyhow!("wl-paste missing")),
            || ClipboardImageAttempt::Unavailable(anyhow::anyhow!("x11 stalled")),
            || ClipboardImageAttempt::Image(mk_img("windows")),
        )
        .unwrap()
        .unwrap();
        assert_eq!(res.data, "windows");

        // 8. Headless WSL (no display) -> skips wl-paste & arboard, goes straight to WSL PowerShell.
        let headless_wsl = LinuxClipboardEnv { wayland_display: false, x11_display: false, wsl: true };
        let res = read_linux_clipboard_image(
            headless_wsl,
            || panic!("wl-paste must not run without WAYLAND_DISPLAY"),
            || panic!("arboard must not run in headless WSL without DISPLAY or WAYLAND_DISPLAY"),
            || ClipboardImageAttempt::Image(mk_img("headless-win")),
        )
        .unwrap()
        .unwrap();
        assert_eq!(res.data, "headless-win");

        // 9. WSLg + Wayland NoImage + PowerShell Unavailable (interop disabled) -> clean Ok(None).
        let res = read_linux_clipboard_image(
            wslg_env,
            || ClipboardImageAttempt::NoImage,
            || panic!("arboard skipped after Wayland NoImage"),
            || ClipboardImageAttempt::Unavailable(anyhow::anyhow!("powershell.exe not found")),
        )
        .unwrap();
        assert!(res.is_none());

        // 10. WSLg + PowerShell InvalidPayload -> propagates Err even after Wayland NoImage.
        let err = read_linux_clipboard_image(
            wslg_env,
            || ClipboardImageAttempt::NoImage,
            || panic!("arboard skipped after Wayland NoImage"),
            || ClipboardImageAttempt::InvalidPayload(anyhow::anyhow!("byte limit")),
        )
        .err()
        .expect("WSL InvalidPayload must error");
        assert!(err.to_string().contains("byte limit"));

        // 11. WSLg + all backends unavailable -> combined error.
        let err = read_linux_clipboard_image(
            wslg_env,
            || ClipboardImageAttempt::Unavailable(anyhow::anyhow!("wl-paste failed")),
            || ClipboardImageAttempt::Unavailable(anyhow::anyhow!("arboard failed")),
            || ClipboardImageAttempt::Unavailable(anyhow::anyhow!("powershell failed")),
        )
        .err()
        .expect("all backends unavailable must error");
        assert!(err.to_string().contains("wl-paste failed") && err.to_string().contains("powershell failed"), "{err}");
    }

    #[cfg(target_os = "linux")]
    fn run_isolated_image_child(test_name: &str, child_marker: &str, set: &[(&str, &str)], remove: &[&str]) {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", test_name, "--nocapture"])
            .env(child_marker, "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for &k in remove {
            cmd.env_remove(k);
        }
        for &(k, v) in set {
            cmd.env(k, v);
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "isolated child test {test_name} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated child test {test_name} did not execute"
        );
    }

    #[cfg(target_os = "linux")]
    fn write_executable_script(dir: &Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn repro_207_wayland_wl_paste_jpeg_and_wsl_powershell_end_to_end() {
        const CHILD_WAYLAND: &str = "MARE_TEST_207_WAYLAND_CHILD";
        const CHILD_WSL: &str = "MARE_TEST_207_WSL_CHILD";
        const CHILD_WSLG_FALLBACK: &str = "MARE_TEST_207_WSLG_FALLBACK_CHILD";

        if std::env::var_os(CHILD_WAYLAND).is_some() {
            let img = from_clipboard(2000).expect("Wayland wl-paste JPEG read must succeed").expect("expected JPEG");
            assert_eq!((img.width, img.height, img.mime), (6, 4, "image/jpeg"));
            return;
        }
        if std::env::var_os(CHILD_WSL).is_some() {
            let img = from_clipboard(2000).expect("WSL powershell.exe PNG read must succeed").expect("expected PNG");
            assert_eq!((img.width, img.height, img.mime), (5, 3, "image/png"));
            return;
        }
        if std::env::var_os(CHILD_WSLG_FALLBACK).is_some() {
            let img = from_clipboard(2000)
                .expect("WSLg fallback to powershell.exe when Wayland has no image must succeed")
                .expect("expected PNG from Windows clipboard");
            assert_eq!((img.width, img.height, img.mime), (5, 3, "image/png"));
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let jpeg_path = dir.path().join("clip.jpg");
        let mut jpeg_bytes = Vec::new();
        DynamicImage::ImageRgb8(image::RgbImage::from_pixel(6, 4, image::Rgb([15, 25, 35])))
            .write_to(&mut Cursor::new(&mut jpeg_bytes), ImageFormat::Jpeg)
            .unwrap();
        std::fs::write(&jpeg_path, &jpeg_bytes).unwrap();

        let png_path = dir.path().join("win.png");
        let png_bytes = STANDARD.decode(encode_rgba_png_b64(5, 3, false)).unwrap();
        std::fs::write(&png_path, &png_bytes).unwrap();

        write_executable_script(
            dir.path(),
            "wl-paste",
            &format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"--list-types\" ]; then\n\
                   if [ \"${{MARE_TEST_207_EMPTY_WAYLAND:-}}\" = \"1\" ]; then\n\
                     printf 'text/plain;charset=utf-8\\n'\n\
                     exit 0\n\
                   fi\n\
                   printf 'text/plain;charset=utf-8\\nimage/jpeg\\n'\n\
                   exit 0\n\
                 fi\n\
                 if [ \"$1\" = \"--no-newline\" ] && [ \"$2\" = \"--type\" ] && [ \"$3\" = \"image/jpeg\" ]; then\n\
                   cat '{}'\n\
                   exit 0\n\
                 fi\n\
                 exit 1\n",
                jpeg_path.display()
            ),
        );
        write_executable_script(dir.path(), "powershell.exe", &format!("#!/bin/sh\ncat '{}'\n", png_path.display()));

        let path_env = format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap_or_default());
        run_isolated_image_child(
            "image::tests::repro_207_wayland_wl_paste_jpeg_and_wsl_powershell_end_to_end",
            CHILD_WAYLAND,
            &[("PATH", &path_env), ("WAYLAND_DISPLAY", "wayland-test-207")],
            &["DISPLAY", "WSL_DISTRO_NAME", "WSL_INTEROP", "MARE_TEST_207_EMPTY_WAYLAND"],
        );
        run_isolated_image_child(
            "image::tests::repro_207_wayland_wl_paste_jpeg_and_wsl_powershell_end_to_end",
            CHILD_WSL,
            &[("PATH", &path_env), ("WSL_DISTRO_NAME", "Ubuntu")],
            &["DISPLAY", "WAYLAND_DISPLAY", "MARE_TEST_207_EMPTY_WAYLAND"],
        );
        run_isolated_image_child(
            "image::tests::repro_207_wayland_wl_paste_jpeg_and_wsl_powershell_end_to_end",
            CHILD_WSLG_FALLBACK,
            &[
                ("PATH", &path_env),
                ("WAYLAND_DISPLAY", "wayland-test-207"),
                ("WSL_DISTRO_NAME", "Ubuntu"),
                ("MARE_TEST_207_EMPTY_WAYLAND", "1"),
            ],
            &["DISPLAY"],
        );
    }
}
