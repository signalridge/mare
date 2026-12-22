//! Images in the terminal: protocol detection, encoding and inline layout.
//!
//! - **protocols**, in order: Kitty graphics, iTerm2 inline images (OSC 1337), sixel; a one-line
//!   text placeholder otherwise;
//! - **detection**: environment first (tmux and Zellij
//!   off, herdr checked before the outer terminal's variables that leak into its panes), then the
//!   startup probe's XTVERSION / DA1 replies (sixel = DA1 attribute 4);
//!   `mare.o.images_protocol` overrides;
//! - **encoding**: decode / scale with `image`; Kitty and iTerm2 get PNG (Kitty chunked 4096
//!   base64 bytes per APC, a stable image id per picture); sixel is encoded with `icy_sixel`;
//!   the work runs off the UI thread on at most 2 workers, deduplicated per picture, queued
//!   requests wait and are never dropped ([`super::image_queue`]); until a picture is ready
//!   its final rows are reserved blank (size from
//!   the file header, [`super::image_header`]) and the UI loop is woken when it is ([`ready`]);
//!   a block waits for its pictures at most 5 s before it commits ([`super::image_hold`]);
//!   results are kept in an LRU;
//! - **deletion**: a Kitty image that changes or leaves the live area is deleted by id
//!   ([`kitty_delete`], called from the frame diff); sixel / iTerm2 pictures are cell content
//!   and are overwritten by the redraw;
//! - **layout**: an image takes `rows` × `cols` cells (from the cell's
//!   pixel size, 9×18 when the terminal didn't report it). It's `rows` empty lines; the last
//!   carries the sequence as [`Line::raw`]: move up to the image's first row, draw without moving
//!   the cursor (Kitty `C=1`, iTerm2 `doNotMoveCursor=1`), move back. No save/restore cursor —
//!   the scroll-region commit path already uses DECSC/DECRC;
//! - **safety**: sequences are built only here and registered with the write exit
//!   ([`super::out::allow_image`]); its final check passes exactly these, so the same sequence
//!   kinds from model, tool or file text stay filtered. Pixel and byte caps per image.

use std::sync::{Arc, LazyLock, Mutex, RwLock};

use base64::Engine as _;
use image::DynamicImage;

use super::style::{Line, Span, Theme};

/// Largest decoded image accepted (pixels); bigger ones are scaled down first.
pub const MAX_PIXELS: u64 = 4096 * 4096;
/// Largest encoded payload written for one image (bytes); bigger ones are scaled down further.
pub const MAX_BYTES: usize = 2 * 1024 * 1024;
/// Largest source file read.
pub const MAX_FILE: u64 = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Protocol {
    Kitty,
    Iterm2,
    Sixel,
    #[default]
    None,
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Self::Kitty => "kitty",
            Self::Iterm2 => "iterm2",
            Self::Sixel => "sixel",
            Self::None => "none",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "kitty" => Some(Self::Kitty),
            "iterm2" => Some(Self::Iterm2),
            "sixel" => Some(Self::Sixel),
            "none" | "off" | "false" => Some(Self::None),
            _ => None,
        }
    }
}

static PROTOCOL: RwLock<Protocol> = RwLock::new(Protocol::None);
/// Cell size in pixels.
static CELL_PX: RwLock<(u32, u32)> = RwLock::new((9, 18));

/// Bumped when the protocol or the cell size changes: renders cached with pictures in them
/// (Markdown, tool-output previews, the streaming answer) hold the old pictures, so their keys
/// carry this and they are built again, queueing the pictures at the new size.
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn generation() -> u64 {
    GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

pub(crate) fn changed() {
    GENERATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
}

pub fn set_protocol(p: Protocol) {
    if std::mem::replace(&mut *PROTOCOL.write().unwrap_or_else(|e| e.into_inner()), p) != p {
        changed();
    }
}
pub fn protocol() -> Protocol {
    *PROTOCOL.read().unwrap_or_else(|e| e.into_inner())
}
pub fn set_cell_px(w: u32, h: u32) {
    if w > 0 && h > 0 && std::mem::replace(&mut *CELL_PX.write().unwrap_or_else(|e| e.into_inner()), (w, h)) != (w, h) {
        changed();
    }
}
pub fn cell_px() -> (u32, u32) {
    *CELL_PX.read().unwrap_or_else(|e| e.into_inner())
}

/// Convert terminal pixel dimensions to cell pixel dimensions. Callers handle zero rows or columns.
pub fn cell_size_from_terminal_pixels(pixel_width: u16, pixel_height: u16, cols: u16, rows: u16) -> (u32, u32) {
    (pixel_width as u32 / cols as u32, pixel_height as u32 / rows as u32)
}

/// Resolve the cell size in pixels from TTY device-pixel metrics and `CSI 16t` probe replies.
///
/// On iTerm2 Retina, `CSI 16t` reports logical points while the TTY `TIOCGWINSZ` pixel size
/// carries backing device pixels, so valid TTY device-pixel metrics are preferred for iTerm2.
/// Other terminals prefer `CSI 16t` and fall back to TTY metrics when `CSI 16t` is absent.
pub fn resolve_cell_px(
    is_iterm2: bool,
    tty_cell_px: Option<(u32, u32)>,
    probe_cell_px: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    let valid = |px: Option<(u32, u32)>| px.filter(|&(w, h)| w > 0 && h > 0);
    let tty = valid(tty_cell_px);
    let probe = valid(probe_cell_px);
    if is_iterm2 { tty.or(probe) } else { probe.or(tty) }
}

fn env_non_empty(var: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    var(key).filter(|v| !v.is_empty())
}

fn env_lower(var: &dyn Fn(&str) -> Option<String>, key: &str) -> String {
    env_non_empty(var, key).unwrap_or_default().to_ascii_lowercase()
}

fn protocol_for_term_program(prog: &str) -> Option<Protocol> {
    match prog {
        "herdr" | "rex" | "kitty" | "ghostty" | "wezterm" | "warpterminal" => Some(Protocol::Kitty),
        "iterm.app" => Some(Protocol::Iterm2),
        "apple_terminal" | "vscode" | "zed" | "alacritty" => Some(Protocol::None),
        _ => None,
    }
}

fn protocol_for_xtversion(xtversion: Option<&str>, da1: &[u32]) -> Option<Protocol> {
    let v = xtversion.unwrap_or("").trim().to_ascii_lowercase();
    if v.is_empty() {
        return None;
    }
    if ["kitty", "ghostty", "wezterm", "konsole", "warp"].iter().any(|t| v.contains(t)) {
        return Some(Protocol::Kitty);
    }
    if v.contains("iterm2") {
        return Some(Protocol::Iterm2);
    }
    Some(if da1.contains(&4) { Protocol::Sixel } else { Protocol::None })
}

fn detect_tiered(
    var: &dyn Fn(&str) -> Option<String>,
    xtversion: Option<&str>,
    da1: &[u32],
    use_da1: bool,
) -> Option<Protocol> {
    if mare_shared::ansi::detect_multiplexer_name(var).is_some() {
        return Some(Protocol::None);
    }
    let (prog, term) = (env_lower(var, "TERM_PROGRAM"), env_lower(var, "TERM"));
    if term == "linux" || term == "dumb" {
        return Some(Protocol::None);
    }
    if matches!(prog.as_str(), "herdr" | "rex") {
        return Some(Protocol::Kitty);
    }
    if let Some(probed) = protocol_for_xtversion(xtversion, da1) {
        return Some(probed);
    }
    // Terminal-specific TERM values (e.g. Kitty/Alacritty launched inside another terminal
    // inheriting TERM_PROGRAM) take precedence over generic TERM_PROGRAM and DA1 fallbacks.
    if term.contains("kitty") || term.contains("ghostty") {
        return Some(Protocol::Kitty);
    }
    if term == "alacritty" || term.starts_with("alacritty-") {
        return Some(Protocol::None);
    }
    if !prog.is_empty() {
        if let Some(known) = protocol_for_term_program(&prog) {
            return Some(known);
        }
        return (use_da1 && da1.contains(&4)).then_some(Protocol::Sixel);
    }
    if use_da1 && da1.contains(&4) {
        return Some(Protocol::Sixel);
    }
    if env_non_empty(var, "KITTY_WINDOW_ID").is_some()
        || env_non_empty(var, "GHOSTTY_RESOURCES_DIR").is_some()
        || env_non_empty(var, "WEZTERM_PANE").is_some()
        || env_non_empty(var, "WARP_SESSION_ID").is_some()
    {
        return Some(Protocol::Kitty);
    }
    if env_non_empty(var, "ITERM_SESSION_ID").is_some() {
        return Some(Protocol::Iterm2);
    }
    None
}

/// What the environment says. `Some(None)`: known to
/// have no usable protocol (multiplexers, terminals without one); `None`: unknown — the probe
/// decides.
pub fn detect_env(var: &dyn Fn(&str) -> Option<String>) -> Option<Protocol> {
    detect_tiered(var, None, &[], false)
}

/// Environment reconciled with the startup probe: multiplexers and non-graphics `TERM` (`linux`/`dumb`)
/// stay off, `herdr`/`rex` keep Kitty graphics, live `XTVERSION` overrides active/inherited env,
/// specific active `TERM`/`TERM_PROGRAM` beat DA1/inherited markers, DA1 sixel overrides inherited
/// outer markers (`KITTY_WINDOW_ID`, `ITERM_SESSION_ID`, etc.), and outer markers are last resort.
pub fn detect(var: &dyn Fn(&str) -> Option<String>, xtversion: Option<&str>, da1: &[u32]) -> Protocol {
    detect_tiered(var, xtversion, da1, true).unwrap_or(Protocol::None)
}

// ---- layout -------------------------------------------------------------------------------------

/// Cells an image of `w`×`h` pixels takes, fitted into `max_cols` × `max_rows` keeping its aspect
/// ratio. Never upscales past the image's own pixel size.
pub fn fit(w: u32, h: u32, max_cols: usize, max_rows: usize) -> (usize, usize) {
    fit_in(w, h, max_cols, max_rows, cell_px())
}

fn fit_in(w: u32, h: u32, max_cols: usize, max_rows: usize, (cw, ch): (u32, u32)) -> (usize, usize) {
    let (w, h) = (w.max(1) as f64, h.max(1) as f64);
    let (max_cols, max_rows) = (max_cols.max(1) as f64, max_rows.max(1) as f64);
    let natural_cols = (w / cw as f64).ceil();
    let cols = natural_cols.min(max_cols).max(1.0);
    let mut rows = (cols * cw as f64 * h / (w * ch as f64)).ceil().max(1.0);
    let mut cols = cols;
    if rows > max_rows {
        rows = max_rows;
        cols = (rows * ch as f64 * w / (h * cw as f64)).ceil().clamp(1.0, max_cols);
    }
    (cols as usize, rows as usize)
}

// ---- encoding -----------------------------------------------------------------------------------

/// Kitty graphics: PNG, base64 in 4096-byte chunks, `C=1` (cursor stays),
/// `q=2` (no replies), a stable image id so a redraw replaces the earlier placement.
pub fn encode_kitty(png: &[u8], cols: usize, rows: usize, id: u32) -> Vec<String> {
    const CHUNK: usize = 4096;
    let b64 = base64::engine::general_purpose::STANDARD.encode(png);
    let params = format!("a=T,f=100,q=2,C=1,c={cols},r={rows},i={id},p=1");
    if b64.len() <= CHUNK {
        return vec![format!("\x1b_G{params};{b64}\x1b\\")];
    }
    let mut out = vec![];
    let mut off = 0;
    while off < b64.len() {
        let end = (off + CHUNK).min(b64.len());
        let more = if end < b64.len() { 1 } else { 0 };
        let chunk = &b64[off..end];
        out.push(if off == 0 {
            format!("\x1b_G{params},m={more};{chunk}\x1b\\")
        } else {
            format!("\x1b_Gm={more};{chunk}\x1b\\")
        });
        off = end;
    }
    out
}

/// iTerm2 inline image: OSC 1337 File, size in cells, cursor not moved.
pub fn encode_iterm2(png: &[u8], cols: usize, rows: usize) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(png);
    format!(
        "\x1b]1337;File=inline=1;size={};width={cols};height={rows};preserveAspectRatio=1;doNotMoveCursor=1:{b64}\x07",
        png.len()
    )
}

/// Sixel via `icy_sixel`: Wu quantization (256 colors), transparent background (`P2=1`), and
/// square pixels (`P1=9`, `1:1` raster attributes).
pub fn encode_sixel(img: &DynamicImage) -> Option<String> {
    let (w, h) = (img.width() as usize, img.height() as usize);
    if w == 0 || h == 0 {
        return None;
    }
    let mut raw = img.to_rgba8().into_raw();
    // icy_sixel treats alpha < 128 as transparent, whereas mare preserves all non-zero alpha
    // pixels as visible colors (only alpha == 0 stays transparent under P2=1).
    for px in raw.as_chunks_mut::<4>().0 {
        if px[3] > 0 {
            px[3] = 255;
        }
    }
    let sixel = icy_sixel::SixelImage::try_from_rgba(raw, w, h)
        .ok()?
        .with_aspect_ratio(icy_sixel::PixelAspectRatio::Square)
        .with_background_mode(icy_sixel::BackgroundMode::Transparent);
    sixel.encode_with(&icy_sixel::EncodeOptions::default()).ok()
}

fn png_bytes(img: &DynamicImage) -> Option<Vec<u8>> {
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

/// FNV-1a: a stable id per picture (Kitty `i=`), 1..2^24.
fn image_id(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in bytes {
        h ^= *b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    (h & 0x00ff_ffff).max(1)
}

/// Kitty image ids placed by a row's raw sequence (the `i=` of each `a=T` command).
pub fn kitty_ids(raw: &str) -> impl Iterator<Item = u32> + '_ {
    raw.split("\x1b_G").skip(1).filter_map(|cmd| {
        let params = cmd.split(';').next()?;
        if !params.split(',').any(|p| p == "a=T") {
            return None;
        }
        params.split(',').find_map(|p| p.strip_prefix("i=")?.parse().ok())
    })
}

/// Delete the placement of a Kitty image that left the live area or changed there (by id; `q=2`
/// keeps the terminal quiet). Registered with the write exit like every core image sequence.
pub fn kitty_delete(id: u32) -> String {
    let s = format!("\x1b_Ga=d,d=i,i={id},p=1,q=2\x1b\\");
    super::out::allow_image(s.as_bytes());
    s
}

// ---- source → lines -----------------------------------------------------------------------------

/// Where an image comes from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    Path(String),
    Bytes(Arc<[u8]>),
    Resource(mare_shared::image_resource::Reference),
}

fn path_label(p: &str) -> String {
    std::path::Path::new(p).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.to_string())
}

enum LoadOutcome {
    Loaded(DynamicImage),
    DeterministicErr(String),
    Transient,
}

impl Source {
    fn label(&self) -> String {
        match self {
            Self::Path(p) => path_label(p),
            Self::Resource(_) => "stored image".into(),
            Self::Bytes(b) => format!("{} bytes", b.len()),
        }
    }

    fn load_with_meta(&self) -> (LoadOutcome, Option<FileStamp>, Option<u64>) {
        match self {
            Self::Path(p) => {
                use std::io::Read as _;
                let file = match open_regular_or_injected_encode(p) {
                    Ok(f) => f,
                    Err(e) => {
                        return if classify_open_error_is_deterministic(&e) {
                            (LoadOutcome::DeterministicErr(e.to_string()), None, None)
                        } else {
                            (LoadOutcome::Transient, None, None)
                        };
                    }
                };
                let Ok(meta) = file.metadata() else {
                    return (LoadOutcome::Transient, None, None);
                };
                let Some(stamp) = stamp_from_metadata_for_path(p, &meta) else {
                    return (LoadOutcome::DeterministicErr("not a regular file".into()), None, None);
                };
                if meta.len() > MAX_FILE {
                    return (LoadOutcome::DeterministicErr("too large".into()), Some(stamp), None);
                }
                let mut bytes = Vec::with_capacity(meta.len() as usize);
                if let Err(e) = file.take(MAX_FILE + 1).read_to_end(&mut bytes) {
                    return if classify_open_error_is_deterministic(&e) {
                        (LoadOutcome::DeterministicErr(e.to_string()), Some(stamp), None)
                    } else {
                        (LoadOutcome::Transient, Some(stamp), None)
                    };
                }
                if bytes.len() as u64 > MAX_FILE {
                    return (LoadOutcome::DeterministicErr("too large".into()), Some(stamp), None);
                }
                match decode_image_bytes(&bytes, None) {
                    Ok(img) => (LoadOutcome::Loaded(img), Some(stamp), None),
                    Err(err) => {
                        let sample = sample_hash_from_slice(&bytes);
                        (LoadOutcome::DeterministicErr(err), Some(stamp), Some(sample))
                    }
                }
            }
            Self::Bytes(b) => {
                if b.len() as u64 > MAX_FILE {
                    return (LoadOutcome::DeterministicErr("too large".into()), None, None);
                }
                match decode_image_bytes(b, None) {
                    Ok(img) => (LoadOutcome::Loaded(img), None, None),
                    Err(err) => (LoadOutcome::DeterministicErr(err), None, None),
                }
            }
            Self::Resource(reference) => {
                let b = match reference.load() {
                    Ok(b) => b,
                    Err(e) => return (LoadOutcome::DeterministicErr(e), None, None),
                };
                if b.len() as u64 > MAX_FILE {
                    return (LoadOutcome::DeterministicErr("too large".into()), None, None);
                }
                match decode_image_bytes(&b, Some((reference.width, reference.height))) {
                    Ok(img) => (LoadOutcome::Loaded(img), None, None),
                    Err(err) => (LoadOutcome::DeterministicErr(err), None, None),
                }
            }
        }
    }
}

fn decode_image_bytes(bytes: &[u8], expected_dims: Option<(u32, u32)>) -> Result<DynamicImage, String> {
    let reader =
        image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().map_err(|e| e.to_string())?;
    let (w, h) = reader.into_dimensions().map_err(|e| e.to_string())?;
    if let Some(expected) = expected_dims
        && (w, h) != expected
    {
        return Err("image resource dimensions changed".into());
    }
    if w as u64 * h as u64 > MAX_PIXELS * 4 {
        return Err(format!("{w}×{h} is too large"));
    }
    image::load_from_memory(bytes).map_err(|e| e.to_string())
}

/// Metadata fingerprint for a local path image so in-place overwrites and recovered partial
/// writes invalidate cached dimensions and encoded payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileStamp {
    pub(crate) len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

pub(crate) fn classify_open_error_is_deterministic(err: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        err.kind(),
        ErrorKind::InvalidInput
            | ErrorKind::NotFound
            | ErrorKind::IsADirectory
            | ErrorKind::NotADirectory
            | ErrorKind::InvalidFilename
    )
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenFaultScope {
    Any,
    EncodeOnly,
}

#[cfg(test)]
type OpenFaultMap =
    Mutex<std::collections::HashMap<String, std::collections::VecDeque<(OpenFaultScope, std::io::ErrorKind)>>>;

#[cfg(test)]
static INJECTED_OPEN_ERRS: LazyLock<OpenFaultMap> = LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

#[cfg(test)]
pub(crate) fn fail_next_open_with(path: &str, kind: std::io::ErrorKind) {
    INJECTED_OPEN_ERRS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(path.to_string())
        .or_default()
        .push_back((OpenFaultScope::Any, kind));
}

#[cfg(test)]
pub(crate) fn fail_next_encode_open_with(path: &str, kind: std::io::ErrorKind) {
    INJECTED_OPEN_ERRS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(path.to_string())
        .or_default()
        .push_back((OpenFaultScope::EncodeOnly, kind));
}

#[cfg(test)]
fn take_injected_open_err(path: &str, is_encode: bool) -> Option<std::io::ErrorKind> {
    let mut g = INJECTED_OPEN_ERRS.lock().unwrap_or_else(|e| e.into_inner());
    let q = g.get_mut(path)?;
    let pos = q.iter().position(|&(scope, _)| scope == OpenFaultScope::Any || is_encode)?;
    let (_, kind) = q.remove(pos)?;
    if q.is_empty() {
        g.remove(path);
    }
    Some(kind)
}

pub(crate) fn open_regular_or_injected(path: &str) -> std::io::Result<std::fs::File> {
    #[cfg(test)]
    if let Some(kind) = take_injected_open_err(path, false) {
        return Err(std::io::Error::new(kind, "injected open error"));
    }
    mare_shared::paths::open_regular_nonblocking(std::path::Path::new(path), path)
}

fn open_regular_or_injected_encode(path: &str) -> std::io::Result<std::fs::File> {
    #[cfg(test)]
    if let Some(kind) = take_injected_open_err(path, true) {
        return Err(std::io::Error::new(kind, "injected open error"));
    }
    mare_shared::paths::open_regular_nonblocking(std::path::Path::new(path), path)
}

#[cfg(test)]
static STAMP_OVERRIDES: LazyLock<Mutex<std::collections::HashMap<String, FileStamp>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

#[cfg(test)]
pub(crate) struct StampOverrideGuard(String);

#[cfg(test)]
impl Drop for StampOverrideGuard {
    fn drop(&mut self) {
        STAMP_OVERRIDES.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

#[cfg(test)]
pub(crate) fn override_stamp_for_test(path: &str, stamp: FileStamp) -> StampOverrideGuard {
    STAMP_OVERRIDES.lock().unwrap_or_else(|e| e.into_inner()).insert(path.to_string(), stamp);
    StampOverrideGuard(path.to_string())
}

pub(crate) fn stamp_from_metadata(meta: &std::fs::Metadata) -> Option<FileStamp> {
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    let (ino, ctime, ctime_nsec) = {
        use std::os::unix::fs::MetadataExt as _;
        (meta.ino(), meta.ctime(), meta.ctime_nsec())
    };
    Some(FileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        ino,
        #[cfg(unix)]
        ctime,
        #[cfg(unix)]
        ctime_nsec,
    })
}

pub(crate) fn stamp_from_metadata_for_path(path: &str, meta: &std::fs::Metadata) -> Option<FileStamp> {
    #[cfg(test)]
    if let Some(fixed) = STAMP_OVERRIDES.lock().unwrap_or_else(|e| e.into_inner()).get(path).copied() {
        return Some(fixed);
    }
    #[cfg(not(test))]
    let _ = path;
    stamp_from_metadata(meta)
}

#[cfg(test)]
pub(crate) fn source_stamp(src: &Source) -> Option<FileStamp> {
    let Source::Path(p) = src else {
        return None;
    };
    let meta = std::fs::metadata(p).ok()?;
    stamp_from_metadata_for_path(p, &meta)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RevalidateResult {
    Unchanged,
    Changed,
    Transient,
}

/// Revalidate `path` in a single open+fstat+read pass so `FileStamp` and content sample hash
/// come from the exact same opened file handle.
pub(crate) fn revalidate_path_single_handle(
    path: &str,
    expected_stamp: Option<FileStamp>,
    expected_sample: Option<u64>,
    check_sample: bool,
) -> RevalidateResult {
    #[cfg(test)]
    tests::gate_recheck(path);
    #[cfg(test)]
    tests::gate_meta(path);
    let mut file = match open_regular_or_injected(path) {
        Ok(f) => f,
        Err(e) => {
            return if classify_open_error_is_deterministic(&e) {
                if expected_stamp.is_some() { RevalidateResult::Changed } else { RevalidateResult::Unchanged }
            } else {
                RevalidateResult::Transient
            };
        }
    };
    let Ok(meta) = file.metadata() else {
        return RevalidateResult::Transient;
    };
    let cur_stamp = stamp_from_metadata_for_path(path, &meta);
    if cur_stamp != expected_stamp {
        return RevalidateResult::Changed;
    }
    if check_sample && let Some(st) = cur_stamp {
        #[cfg(test)]
        tests::gate_sample(path);
        let Some(s) = sample_hash_from_file(&mut file, st.len) else {
            return RevalidateResult::Transient;
        };
        if Some(s) != expected_sample {
            return RevalidateResult::Changed;
        }
    }
    RevalidateResult::Unchanged
}

fn compute_sample_hash(len: u64, head: &[u8], tail: &[u8]) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = rustc_hash::FxHasher::default();
    len.hash(&mut h);
    head.hash(&mut h);
    tail.hash(&mut h);
    h.finish()
}

fn sample_hash_from_slice(bytes: &[u8]) -> u64 {
    let len = bytes.len() as u64;
    let head = &bytes[..bytes.len().min(64)];
    let tail = if bytes.len() > 64 { &bytes[bytes.len() - 64..] } else { &[][..] };
    compute_sample_hash(len, head, tail)
}

pub(crate) fn sample_hash_from_file(file: &mut std::fs::File, len: u64) -> Option<u64> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    if len > MAX_FILE {
        return None;
    }
    let mut head = [0u8; 64];
    let n = file.read(&mut head).ok()?;
    let mut tail = [0u8; 64];
    let tail_slice = if len > 64 {
        let _ = file.seek(SeekFrom::End(-64));
        let m = file.read(&mut tail).ok()?;
        &tail[..m]
    } else {
        &[][..]
    };
    Some(compute_sample_hash(len, &head[..n], tail_slice))
}

#[cfg(all(test, unix))]
pub(crate) fn path_sample_hash(path: &str) -> Option<u64> {
    let mut file = mare_shared::paths::open_regular_nonblocking(std::path::Path::new(path), path).ok()?;
    let len = file.metadata().ok()?.len();
    sample_hash_from_file(&mut file, len)
}

/// Encoded image for one (source, size, protocol, cell size): cached, since nodes re-render every frame.
#[derive(Clone)]
struct Encoded {
    rows: usize,
    dims: (u32, u32),
    seqs: Arc<[String]>,
}

/// One prepared picture: source, size limits, protocol and cell size — keyed purely in memory
/// so the render thread never calls `std::fs` synchronously.
type CacheKey = (Source, usize, usize, Protocol, (u32, u32));
type Done = Result<Encoded, String>;
#[derive(Clone)]
struct CacheEntry {
    done: Done,
    stamp: Option<FileStamp>,
    /// Content head/tail sample hash recorded when a local `Source::Path` failed to decode, so an
    /// in-place overwrite within the same filesystem timestamp tick still invalidates the cached `Err`.
    err_sample: Option<u64>,
    seq: u64,
    verified_at: std::time::Instant,
}
static CACHE: Mutex<Option<lru::LruCache<CacheKey, CacheEntry>>> = Mutex::new(None);
const CACHE_MAX: std::num::NonZeroUsize = std::num::NonZeroUsize::new(32).unwrap();
const CACHE_CHECK_COOLDOWN: std::time::Duration = std::time::Duration::from_millis(20);
static DECODE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_decode_seq() -> u64 {
    DECODE_SEQ.fetch_add(1, std::sync::atomic::Ordering::AcqRel)
}

enum CacheLookup {
    Hit(Done),
    Revalidating,
    Miss,
}

fn cached(key: &CacheKey, blocking_mode: bool) -> CacheLookup {
    let entry = {
        let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_mut().and_then(|c| c.get(key).cloned())
    };
    let Some(entry) = entry else {
        return CacheLookup::Miss;
    };
    if let Source::Path(_) = &key.0 {
        let is_err = entry.done.is_err();
        if blocking_mode {
            let job = SAMPLE_QUEUE.submit((key.clone(), entry.stamp, entry.err_sample, entry.seq, is_err));
            match job.try_wait() {
                Some(RevalidateResult::Changed) => return CacheLookup::Miss,
                Some(RevalidateResult::Transient) | None if is_err => {
                    mark_replay_pending();
                    schedule_delayed_notify(CACHE_CHECK_COOLDOWN);
                    return CacheLookup::Revalidating;
                }
                _ => {}
            }
        } else if entry.verified_at.elapsed() >= CACHE_CHECK_COOLDOWN {
            let job = SAMPLE_QUEUE.submit((key.clone(), entry.stamp, entry.err_sample, entry.seq, is_err));
            match job.poll() {
                super::image_queue::Poll::Ready(RevalidateResult::Changed) => return CacheLookup::Miss,
                super::image_queue::Poll::Pending | super::image_queue::Poll::Ready(RevalidateResult::Transient)
                    if is_err =>
                {
                    return CacheLookup::Revalidating;
                }
                super::image_queue::Poll::Dropped if is_err => {
                    schedule_delayed_notify(CACHE_CHECK_COOLDOWN);
                    return CacheLookup::Revalidating;
                }
                _ => {}
            }
        }
    }
    CacheLookup::Hit(entry.done)
}

pub(crate) fn invalidate_path_cache_if_stamp(path: &str, stale_stamp: Option<FileStamp>) {
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(cache) = guard.as_mut() else {
        return;
    };
    let doomed: Vec<CacheKey> = cache
        .iter()
        .filter(|&(k, entry)| matches!(&k.0, Source::Path(p) if p == path) && entry.stamp == stale_stamp)
        .map(|(k, _)| k.clone())
        .collect();
    for k in doomed {
        cache.pop(&k);
    }
}

#[cfg(test)]
pub(crate) fn has_cached_path_stamp(path: &str, expected_stamp: Option<FileStamp>) -> bool {
    CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|c| {
        c.iter().any(|(k, entry)| matches!(&k.0, Source::Path(p) if p == path) && entry.stamp == expected_stamp)
    })
}

// ---- preprocessing --
//
// The draw path never decodes or opens files synchronously: a picture that isn't in the cache is
// queued and keeps its final rows blank until a worker has prepared it; the worker stores it and
// wakes the UI loop ([`ready`]), whose next frame draws it. Every key carries the cell size and
// the size limits, so a resize that changes them queues the new size instead of reusing an old
// encoding.

/// Pictures prepared at once.
const WORKERS: usize = 2;

static ENCODE_BACKOFF: super::image_queue::TransientBackoff<CacheKey> = super::image_queue::TransientBackoff::new();

#[derive(Clone)]
enum PreparedResult {
    Ready(Done),
    Transient,
}

#[derive(Clone)]
struct Prepared {
    result: PreparedResult,
    stamp: Option<FileStamp>,
    err_sample: Option<u64>,
    decoded_dims: Option<(u32, u32)>,
    seq: u64,
}

static QUEUE: LazyLock<super::image_queue::Queue<CacheKey, Prepared>> = LazyLock::new(|| {
    super::image_queue::Queue::with_hooks(
        WORKERS,
        super::image_queue::DEFAULT_MAX_WAITING,
        |key| {
            let seq = next_decode_seq();
            let (result, stamp, err_sample, decoded_dims) = std::panic::catch_unwind(|| prepare(key))
                .unwrap_or_else(|_| (PreparedResult::Ready(Err("decode failed".into())), None, None, None));
            Prepared { result, stamp, err_sample, decoded_dims, seq }
        },
        |key, res| {
            let done = match &res.result {
                PreparedResult::Transient => {
                    ENCODE_BACKOFF.record_failure(key.clone());
                    return;
                }
                PreparedResult::Ready(d) => {
                    ENCODE_BACKOFF.clear(key);
                    d
                }
            };
            let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
            let cache = guard.get_or_insert_with(|| lru::LruCache::new(CACHE_MAX));
            if cache.peek(key).is_some_and(|existing| existing.seq > res.seq) {
                return;
            }
            cache.put(
                key.clone(),
                CacheEntry {
                    done: done.clone(),
                    stamp: res.stamp,
                    err_sample: res.err_sample,
                    seq: res.seq,
                    verified_at: std::time::Instant::now(),
                },
            );
            drop(guard);
            if done.is_ok()
                && let Source::Path(p) = &key.0
                && let Some(dims) = res.decoded_dims
            {
                super::image_header::record_decoded_dimensions(p, dims, res.stamp);
            }
        },
        |key, res| match &res.result {
            PreparedResult::Transient => {
                if let Some((attempt, retry_at)) = ENCODE_BACKOFF.pending_deadline(key) {
                    schedule_delayed_notify_at(retry_at);
                    #[cfg(test)]
                    if let Source::Path(p) = &key.0 {
                        tests::emit_path_event(p, tests::TestEvent::EncodeTransient(attempt));
                    }
                    let _ = attempt;
                    return;
                }
                notify_ready();
                #[cfg(test)]
                if let Source::Path(p) = &key.0 {
                    let attempt = ENCODE_BACKOFF.peek(key).map_or(0, |(n, _)| n);
                    tests::emit_path_event(p, tests::TestEvent::EncodeTransient(attempt));
                }
            }
            PreparedResult::Ready(_) => {
                notify_ready();
                #[cfg(test)]
                if let Some(ev_key) = test_source_key(&key.0) {
                    tests::emit_path_event(&ev_key, tests::TestEvent::EncodeDone);
                }
            }
        },
        |key| {
            notify_ready();
            #[cfg(test)]
            if let Some(ev_key) = test_source_key(&key.0) {
                tests::emit_path_event(&ev_key, tests::TestEvent::EncodeDropped);
            }
            let _ = key;
        },
    )
});

#[cfg(test)]
fn test_source_key(src: &Source) -> Option<String> {
    match src {
        Source::Path(p) => Some(p.clone()),
        Source::Resource(r) => Some(format!("resource:{}", r.key)),
        Source::Bytes(_) => None,
    }
}

type SampleKey = (CacheKey, Option<FileStamp>, Option<u64>, u64, bool);

static SAMPLE_QUEUE: LazyLock<super::image_queue::Queue<SampleKey, RevalidateResult>> = LazyLock::new(|| {
    super::image_queue::Queue::with_hooks(
        1,
        super::image_queue::DEFAULT_MAX_WAITING,
        |(key, expected_stamp, expected_sample, _seq, is_err): &SampleKey| match &key.0 {
            Source::Path(p) => revalidate_path_single_handle(p, *expected_stamp, *expected_sample, *is_err),
            _ => RevalidateResult::Unchanged,
        },
        |(key, expected_stamp, _expected_sample, expected_seq, _is_err): &SampleKey, &outcome| match outcome {
            RevalidateResult::Changed => {
                let mut popped = false;
                let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(cache) = guard.as_mut()
                    && cache.peek(key).is_some_and(|e| e.seq == *expected_seq)
                {
                    cache.pop(key);
                    popped = true;
                }
                drop(guard);
                if popped {
                    if let Source::Path(p) = &key.0 {
                        super::image_header::invalidate_path_if_stamp(p, *expected_stamp);
                    }
                    changed();
                }
            }
            RevalidateResult::Unchanged => {
                let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(cache) = guard.as_mut()
                    && let Some(entry) = cache.peek_mut(key)
                    && entry.seq == *expected_seq
                {
                    entry.verified_at = std::time::Instant::now();
                }
            }
            RevalidateResult::Transient => {}
        },
        |(key, _, _, _, was_err), &outcome| {
            match outcome {
                RevalidateResult::Changed => notify_ready(),
                RevalidateResult::Unchanged if *was_err => notify_ready(),
                RevalidateResult::Transient if *was_err => schedule_delayed_notify(CACHE_CHECK_COOLDOWN),
                RevalidateResult::Unchanged | RevalidateResult::Transient => {}
            }
            #[cfg(test)]
            if let Source::Path(p) = &key.0 {
                tests::emit_path_event(p, tests::TestEvent::EncodeRecheckDone(outcome));
            }
            let _ = key;
        },
        |(key, _, _, _, _)| {
            notify_ready();
            #[cfg(test)]
            if let Source::Path(p) = &key.0 {
                tests::emit_path_event(p, tests::TestEvent::EncodeDropped);
            }
            let _ = key;
        },
    )
});

struct DelayedWakeState {
    deadlines: Vec<std::time::Instant>,
    active: bool,
    #[cfg(test)]
    handle: Option<std::thread::JoinHandle<()>>,
}

static DELAYED_WAKE: Mutex<DelayedWakeState> = Mutex::new(DelayedWakeState {
    deadlines: Vec::new(),
    active: false,
    #[cfg(test)]
    handle: None,
});
static DELAYED_WAKE_CV: std::sync::Condvar = std::sync::Condvar::new();

#[cfg(test)]
static FAIL_NEXT_DELAYED_WAKE_SPAWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn instant_abs_diff(a: std::time::Instant, b: std::time::Instant) -> std::time::Duration {
    if a >= b { a - b } else { b - a }
}

pub(crate) fn schedule_delayed_notify(delay: std::time::Duration) {
    schedule_delayed_notify_at(std::time::Instant::now() + delay);
}

pub(crate) fn schedule_delayed_notify_at(target: std::time::Instant) {
    let mut st = DELAYED_WAKE.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    st.deadlines.retain(|&d| d > now || d == target);
    if !st.deadlines.iter().any(|&d| instant_abs_diff(d, target) <= std::time::Duration::from_millis(1)) {
        if st.deadlines.len() >= 64
            && let Some((idx, _)) = st.deadlines.iter().enumerate().max_by_key(|&(_, d)| *d)
        {
            st.deadlines.swap_remove(idx);
        }
        st.deadlines.push(target);
    }
    if st.active {
        DELAYED_WAKE_CV.notify_one();
        return;
    }

    #[cfg(test)]
    if FAIL_NEXT_DELAYED_WAKE_SPAWN.swap(false, std::sync::atomic::Ordering::AcqRel) {
        return;
    }

    // Hold `DELAYED_WAKE` across `spawn` so concurrent callers cannot observe `active == true`
    // while a spawn attempt is failing and strand their deadlines without a wake thread.
    if let Ok(handle) = std::thread::Builder::new().name("mare-image-wake".into()).spawn(|| {
        loop {
            let mut st = DELAYED_WAKE.lock().unwrap_or_else(|e| e.into_inner());
            let now = std::time::Instant::now();
            if st.deadlines.iter().any(|&d| d <= now) {
                st.deadlines.retain(|&d| d > now);
                drop(st);
                notify_ready();
                #[cfg(test)]
                tests::emit_delayed_wake();
                continue;
            }
            let Some(next) = st.deadlines.iter().copied().min() else {
                st.active = false;
                return;
            };
            let wait = next.saturating_duration_since(now);
            let (guard, _) = DELAYED_WAKE_CV.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner());
            drop(guard);
        }
    }) {
        st.active = true;
        #[cfg(test)]
        {
            if let Some(prev) = st.handle.replace(handle) {
                drop(st);
                let _ = prev.join();
            }
        }
        #[cfg(not(test))]
        let _ = handle;
    }
}

#[cfg(test)]
pub(crate) fn reset_delayed_wake_for_test() {
    FAIL_NEXT_DELAYED_WAKE_SPAWN.store(false, std::sync::atomic::Ordering::Release);
    let handle = {
        let mut st = DELAYED_WAKE.lock().unwrap_or_else(|e| e.into_inner());
        st.deadlines.clear();
        DELAYED_WAKE_CV.notify_all();
        st.handle.take()
    };
    if let Some(h) = handle {
        let _ = h.join();
    }
}

#[cfg(test)]
pub(crate) struct DelayedWakeResetGuard;

#[cfg(test)]
impl DelayedWakeResetGuard {
    pub(crate) fn new() -> Self {
        reset_delayed_wake_for_test();
        Self
    }
}

#[cfg(test)]
impl Drop for DelayedWakeResetGuard {
    fn drop(&mut self) {
        reset_delayed_wake_for_test();
    }
}

static REPLAY_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub(crate) fn mark_replay_pending() {
    REPLAY_PENDING.store(true, std::sync::atomic::Ordering::Release);
}
pub fn take_replay_pending() -> bool {
    REPLAY_PENDING.swap(false, std::sync::atomic::Ordering::AcqRel)
}

static READY: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();

fn ready_notify() -> &'static tokio::sync::Notify {
    READY.get_or_init(tokio::sync::Notify::new)
}

pub(crate) fn notify_ready() {
    ready_notify().notify_one();
}

pub(crate) fn is_blocking() -> bool {
    BLOCKING.with(|b| b.get())
}

/// Resolves when a queued picture has been prepared: the UI loop draws a frame (a wake-up that
/// arrives while nobody waits is kept for the next wait, so none is lost).
pub async fn ready() {
    ready_notify().notified().await
}

thread_local! {
    static WINDOW:std::cell::Cell<Option<(usize,usize)>>=const {std::cell::Cell::new(None)};
    static BASE_ROW:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
    static SUPPRESSED:std::cell::Cell<u64>=const {std::cell::Cell::new(0)};
    static VIEWPORT_ROWS:std::cell::Cell<Option<usize>>=const {std::cell::Cell::new(None)};
    static VIEWPORT_READS:std::cell::Cell<u64>=const {std::cell::Cell::new(0)};
}
pub fn layout_pass_active() -> bool {
    MEASURE_ONLY.with(|v| v.get()) || WINDOW.with(|v| v.get().is_some())
}
pub fn suppressed() -> u64 {
    SUPPRESSED.with(|v| v.get())
}
pub fn window(start: usize, end: usize) -> Window {
    Window(WINDOW.with(|v| v.replace(Some((start, end)))), BASE_ROW.with(|v| v.replace(0)))
}
pub struct Window(Option<(usize, usize)>, usize);
impl Drop for Window {
    fn drop(&mut self) {
        WINDOW.with(|v| v.set(self.0));
        BASE_ROW.with(|v| v.set(self.1));
    }
}
/// Clamp inline image height (`max_rows`) to the visible viewport height while this guard is active.
pub fn viewport_rows(rows: usize) -> ViewportRows {
    ViewportRows(VIEWPORT_ROWS.with(|v| v.replace(Some(rows.max(1)))))
}
/// Count of image layouts on this thread that read the [`viewport_rows`] clamp; a caller caching
/// rendered lines compares it before/after a render to know whether the output depends on it.
pub fn viewport_reads() -> u64 {
    VIEWPORT_READS.with(|v| v.get())
}
pub struct ViewportRows(Option<usize>);
impl Drop for ViewportRows {
    fn drop(&mut self) {
        VIEWPORT_ROWS.with(|v| v.set(self.0));
    }
}
fn clamped_rows(max_rows: usize, with_caption: bool) -> (usize, bool) {
    let m = max_rows.max(1);
    match VIEWPORT_ROWS.with(|v| v.get()) {
        Some(vp) => {
            VIEWPORT_READS.with(|v| v.set(v.get().wrapping_add(1)));
            let vp = vp.max(1);
            if with_caption && vp >= 2 {
                (m.min(vp - 1).max(1), true)
            } else if with_caption {
                (1, false)
            } else {
                (m.min(vp).max(1), false)
            }
        }
        None => (m, with_caption),
    }
}
/// Clear any raw graphic placement sequences whose preceding rows were trimmed from the top of a
/// visible slice (`up > idx`), so cursor-up sequences can never seek above the viewport top edge.
pub fn strip_clipped_raw_images(lines: &mut [Line]) {
    for (idx, line) in lines.iter_mut().enumerate() {
        let Some(raw) = line.raw.as_deref() else {
            continue;
        };
        let up = raw
            .strip_prefix("\r\x1b[")
            .and_then(|rest| rest.split_once('A'))
            .and_then(|(n, _)| n.parse::<usize>().ok())
            .unwrap_or(0);
        if up > idx {
            line.raw = None;
        }
    }
}
pub fn row_offset(rows: usize) -> RowOffset {
    RowOffset(BASE_ROW.with(|v| v.replace(v.get().saturating_add(rows))))
}
pub struct RowOffset(usize);
impl Drop for RowOffset {
    fn drop(&mut self) {
        BASE_ROW.with(|v| v.set(self.0));
    }
}

/// Layout-only passes reserve rows from known dimensions without IO, queueing or protocol bytes.
pub fn measure_only() -> MeasureOnly {
    MeasureOnly(MEASURE_ONLY.with(|v| v.replace(true)))
}
pub struct MeasureOnly(bool);
impl Drop for MeasureOnly {
    fn drop(&mut self) {
        MEASURE_ONLY.with(|v| v.set(self.0));
    }
}
thread_local! {static MEASURE_ONLY:std::cell::Cell<bool>=const {std::cell::Cell::new(false)};}

thread_local! {
    /// Reserved areas this thread drew for pictures still being prepared.
    static WAITED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Text placeholders drawn instead of a picture not ready yet (see [`degrade`]).
    static DEGRADED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Rendering here waits for the picture instead (see [`blocking`]).
    static BLOCKING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Rendering here draws a picture not ready yet as its text placeholder (see [`degrade`]).
    static DEGRADE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Reserved areas drawn on this thread for pictures not prepared yet. A render that raised it
/// has blank rows where a picture will be: don't commit it to the scrollback.
pub fn waited() -> u64 {
    WAITED.with(|w| w.get())
}

/// Renders on this thread that drew a picture not ready yet (reserved rows or, under
/// [`degrade`], text): their output changes once it's ready, so caches don't keep it.
pub fn unsettled() -> u64 {
    WAITED.with(|w| w.get()) + DEGRADED.with(|d| d.get())
}

/// While the guard lives, a picture that isn't ready is drawn as its one-line text placeholder
/// (the commit of a block that waited too long, [`super::image_hold`]); it stays queued.
#[must_use]
pub fn degrade() -> Degrade {
    Degrade(DEGRADE.with(|d| d.replace(true)))
}

/// See [`degrade`]; dropping it restores the previous mode.
pub struct Degrade(bool);

impl Drop for Degrade {
    fn drop(&mut self) {
        DEGRADE.with(|d| d.set(self.0));
    }
}

/// While the guard lives, this thread's renders wait for their pictures (through the same
/// queue) instead of drawing placeholders: for output that can't be drawn again, the history
/// rebuilt into the scrollback after a resize.
#[must_use]
pub fn blocking() -> Blocking {
    Blocking(BLOCKING.with(|b| b.replace(true)))
}

/// See [`blocking`]; dropping it restores the previous mode.
pub struct Blocking(bool);

impl Drop for Blocking {
    fn drop(&mut self) {
        BLOCKING.with(|b| b.set(self.0));
    }
}

pub(crate) fn note_pending_local_image() {
    if DEGRADE.with(|d| d.get()) {
        DEGRADED.with(|d| d.set(d.get() + 1));
    } else if !MEASURE_ONLY.with(|v| v.get()) {
        WAITED.with(|w| w.set(w.get() + 1));
    }
}

/// The prepared picture, or `None` while it is queued or awaiting retry backoff (then it is queued now, at most once).
fn encode(src: &Source, max_cols: usize, max_rows: usize, proto: Protocol) -> Option<Done> {
    let blocking_mode = BLOCKING.with(|b| b.get());
    let key = (src.clone(), max_cols, max_rows, proto, cell_px());
    if let Some((_, retry_after)) = ENCODE_BACKOFF.pending_deadline(&key) {
        if blocking_mode {
            mark_replay_pending();
        }
        schedule_delayed_notify_at(retry_after);
        return None;
    }
    match cached(&key, blocking_mode) {
        CacheLookup::Hit(v) => return Some(v),
        CacheLookup::Revalidating => return None,
        CacheLookup::Miss => {}
    }
    let job = QUEUE.submit(key);
    if blocking_mode && !matches!(src, Source::Resource(_)) {
        return match job.try_wait() {
            Some(Prepared { result: PreparedResult::Ready(done), .. }) => Some(done),
            Some(Prepared { result: PreparedResult::Transient, .. }) => {
                mark_replay_pending();
                None
            }
            None => {
                mark_replay_pending();
                schedule_delayed_notify(CACHE_CHECK_COOLDOWN);
                None
            }
        };
    }
    // Resource loaders need the Lua event loop; never block that thread during replay.
    match job.poll() {
        super::image_queue::Poll::Ready(p) => match p.result {
            PreparedResult::Ready(done) => Some(done),
            PreparedResult::Transient => {
                if blocking_mode {
                    mark_replay_pending();
                }
                None
            }
        },
        super::image_queue::Poll::Dropped => {
            if blocking_mode {
                mark_replay_pending();
            }
            schedule_delayed_notify(CACHE_CHECK_COOLDOWN);
            None
        }
        super::image_queue::Poll::Pending => {
            if blocking_mode && matches!(src, Source::Resource(_)) {
                mark_replay_pending();
            }
            None
        }
    }
}

/// Cache-only decoded dimensions and final encoded row count for layout & measurement consistency.
fn cached_encoded_info(src: &Source, max_cols: usize, max_rows: usize, proto: Protocol) -> Option<((u32, u32), usize)> {
    CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|c| c.peek(&(src.clone(), max_cols, max_rows, proto, cell_px())))
        .and_then(|entry| entry.done.as_ref().ok().map(|enc| (enc.dims, enc.rows)))
}

fn sixel_scaled_height(w: u32, h: u32, tw: u32, th: u32) -> u32 {
    if w == 0 || h == 0 {
        return 1;
    }
    if tw >= w && th >= h {
        return h;
    }
    let ratio = f64::min(f64::from(tw) / f64::from(w), f64::from(th) / f64::from(h));
    (f64::from(h) * ratio).round().max(1.0) as u32
}

fn initial_reserved_rows(
    w: u32,
    h: u32,
    max_cols: usize,
    max_rows: usize,
    proto: Protocol,
    (cw, ch): (u32, u32),
) -> usize {
    let (cols, rows) = fit_in(w, h, max_cols, max_rows, (cw, ch));
    if proto == Protocol::Sixel {
        let tw = (cols as u32 * cw).min(w);
        let th = (rows as u32 * ch).min(h);
        let scaled_h = sixel_scaled_height(w, h, tw, th);
        (scaled_h.div_ceil(ch) as usize).max(1)
    } else {
        rows
    }
}

/// Cache-only failure observation for a node's complete source fallback; never performs IO.
pub fn failed(src: &Source, max_cols: usize, max_rows: usize, width: usize) -> bool {
    let (mr, _) = clamped_rows(max_rows, true);
    let (mc, proto, px) = (max_cols.min(width).max(1), protocol(), cell_px());
    CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|c| c.get(&(src.clone(), mc, mr, proto, px)))
        .is_some_and(|entry| entry.done.is_err())
}

type PrepareOutcome = (PreparedResult, Option<FileStamp>, Option<u64>, Option<(u32, u32)>);

fn prepare(key: &CacheKey) -> PrepareOutcome {
    let (src, max_cols, max_rows, proto, (cw, ch)) = key;
    let (max_cols, max_rows, proto, cw, ch) = (*max_cols, *max_rows, *proto, *cw, *ch);
    #[cfg(test)]
    tests::gate(src);
    let (img_res, stamp, err_sample) = src.load_with_meta();
    let img = match img_res {
        LoadOutcome::Loaded(i) => i,
        LoadOutcome::DeterministicErr(e) => return (PreparedResult::Ready(Err(e)), stamp, err_sample, None),
        LoadOutcome::Transient => return (PreparedResult::Transient, stamp, None, None),
    };
    let decoded_dims = (img.width(), img.height());
    let done = (|| {
        // the same layout the reserved area had (from the header's size)
        let (cols, rows) = fit_in(img.width(), img.height(), max_cols, max_rows, (cw, ch));
        // pixels the cells hold: never send more than that (and never more than the cap)
        let mut tw = (cols as u32 * cw).min(img.width());
        let mut th = (rows as u32 * ch).min(img.height());
        let mut out = None;
        let mut final_rows = rows;
        for _ in 0..4 {
            let scaled = if tw < img.width() || th < img.height() {
                img.resize(tw, th, image::imageops::Triangle)
            } else {
                img.clone()
            };
            let seqs: Vec<String> = match proto {
                Protocol::Kitty => {
                    let png = png_bytes(&scaled).ok_or("png encode failed")?;
                    encode_kitty(&png, cols, rows, image_id(&png))
                }
                Protocol::Iterm2 => vec![encode_iterm2(&png_bytes(&scaled).ok_or("png encode failed")?, cols, rows)],
                Protocol::Sixel => vec![encode_sixel(&scaled).ok_or("sixel encode failed")?],
                Protocol::None => vec![],
            };
            if seqs.iter().map(String::len).sum::<usize>() <= MAX_BYTES {
                if proto == Protocol::Sixel {
                    final_rows = (scaled.height().div_ceil(ch) as usize).max(1);
                }
                out = Some(seqs);
                break;
            }
            // over the byte cap: halve the pixels and try again
            tw = (tw / 2).max(1);
            th = (th / 2).max(1);
        }
        let seqs = out.ok_or("too large to send")?;
        Ok(Encoded { rows: final_rows, dims: decoded_dims, seqs: seqs.into() })
    })();
    (PreparedResult::Ready(done), stamp, err_sample, Some(decoded_dims))
}

/// Narrowest room (cells) a picture is drawn in; narrower gets the text placeholder.
pub const MIN_COLS: usize = 4;

/// The text shown when there's no protocol or the image can't be loaded.
pub fn placeholder(src: &Source, note: Option<&str>, width: usize, theme: &Theme) -> Vec<Line> {
    placeholder_with_label(src, None, note, width, theme)
}

/// Like [`placeholder`], allowing an optional path hint to supply the display label for
/// in-memory image bytes.
pub fn placeholder_with_label(
    src: &Source,
    path_hint: Option<&str>,
    note: Option<&str>,
    width: usize,
    theme: &Theme,
) -> Vec<Line> {
    let dims = match super::image_header::lookup_nonblocking(src) {
        super::image_header::Lookup::Ready(d) => d,
        super::image_header::Lookup::BudgetExceeded | super::image_header::Lookup::Pending => None,
    };
    placeholder_inner(src, path_hint, note, width, theme, dims)
}

fn placeholder_inner(
    src: &Source,
    path_hint: Option<&str>,
    note: Option<&str>,
    width: usize,
    theme: &Theme,
    dims: Option<(u32, u32)>,
) -> Vec<Line> {
    let label = path_hint.filter(|p| !p.is_empty()).map(path_label).unwrap_or_else(|| src.label());
    let mut t = format!("[image: {label}");
    if let Some((w, h)) = dims {
        use std::fmt::Write as _;
        let _ = write!(t, " {w}×{h}");
    }
    if let Some(n) = note {
        t.push_str(" — ");
        t.push_str(n);
    }
    t.push(']');
    vec![super::style::truncate_line(&Line::new(vec![Span::styled(t, theme.fg("md.image"))]), width)]
}

/// An image as layout lines (`mare.ui.image`, Markdown images, the `images` plugin).
pub fn render(src: &Source, max_rows: usize, max_cols: usize, width: usize, theme: &Theme) -> Vec<Line> {
    render_inner(src, max_rows, max_cols, width, theme, None, None, false)
}

/// A stable image occurrence, independent of the shared source/PNG encoding cache. Reusing a
/// Kitty content id would delete every other placement when that data is retransmitted.
pub fn render_with_id(
    src: &Source,
    max_rows: usize,
    max_cols: usize,
    width: usize,
    theme: &Theme,
    image_id: u32,
) -> Vec<Line> {
    render_inner(src, max_rows, max_cols, width, theme, Some(image_id), None, false)
}

/// Like [`render_with_id`], carrying an optional path hint for placeholder display when `src`
/// holds decoded bytes, plus a one-line text cue below the reserved image rows.
pub fn render_with_label(
    src: &Source,
    max_rows: usize,
    max_cols: usize,
    width: usize,
    theme: &Theme,
    image_id: u32,
    path_hint: Option<&str>,
) -> Vec<Line> {
    render_inner(src, max_rows, max_cols, width, theme, Some(image_id), path_hint, true)
}

#[allow(clippy::too_many_arguments)]
fn render_inner(
    src: &Source,
    max_rows: usize,
    max_cols: usize,
    width: usize,
    theme: &Theme,
    occurrence: Option<u32>,
    path_hint: Option<&str>,
    emit_caption: bool,
) -> Vec<Line> {
    let proto = protocol();
    if matches!(src,Source::Resource(reference) if reference.resolver.closed()) {
        return placeholder_inner(src, path_hint, Some("image resolver closed"), width, theme, None);
    }
    let max_cols = max_cols.min(width).max(1);
    let (max_rows, caption_allowed) = clamped_rows(max_rows, emit_caption);
    if proto == Protocol::None || max_cols < MIN_COLS {
        return match super::image_header::lookup_nonblocking(src) {
            super::image_header::Lookup::Ready(dims) => placeholder_inner(src, path_hint, None, width, theme, dims),
            super::image_header::Lookup::BudgetExceeded => placeholder_inner(src, path_hint, None, width, theme, None),
            super::image_header::Lookup::Pending => {
                note_pending_local_image();
                placeholder_inner(src, path_hint, None, width, theme, None)
            }
        };
    }
    // the size from the header (non-blocking cache lookup + background probe): unreadable means it can't be drawn
    let cached_info = cached_encoded_info(src, max_cols, max_rows, proto);
    let known_dims = match super::image_header::lookup_nonblocking(src) {
        super::image_header::Lookup::Ready(Some(dims)) => Some(dims),
        super::image_header::Lookup::BudgetExceeded => cached_info.map(|(dims, _)| dims),
        super::image_header::Lookup::Ready(None) => {
            return placeholder_inner(src, path_hint, None, width, theme, None);
        }
        super::image_header::Lookup::Pending => {
            if MEASURE_ONLY.with(|v| v.get()) {
                SUPPRESSED.with(|v| v.set(v.get() + 1));
                return vec![Line::empty()];
            }
            if DEGRADE.with(|d| d.get()) {
                DEGRADED.with(|d| d.set(d.get() + 1));
                return placeholder_inner(src, path_hint, None, width, theme, None);
            }
            WAITED.with(|w| w.set(w.get() + 1));
            return vec![Line::empty()];
        }
    };
    if let Some((w, h)) = known_dims
        && w as u64 * h as u64 > MAX_PIXELS * 4
    {
        return placeholder_inner(src, path_hint, Some(&format!("{w}×{h} is too large")), width, theme, Some((w, h)));
    }
    let reserved_rows = match (known_dims, cached_info) {
        (Some(kdims), Some((edims, enc_rows))) if kdims == edims => enc_rows,
        (Some((w, h)), _) => initial_reserved_rows(w, h, max_cols, max_rows, proto, cell_px()),
        (None, _) => 1,
    };
    let show_caption = caption_allowed && reserved_rows >= 2;
    let append_caption = |mut lines: Vec<Line>| -> Vec<Line> {
        if show_caption {
            lines.extend(placeholder_inner(src, path_hint, None, width, theme, known_dims));
        }
        lines
    };
    let outside = known_dims.is_some()
        && WINDOW.with(|window| {
            window.get().is_some_and(|(start, end)| {
                BASE_ROW.with(|base| {
                    let b = base.get();
                    b >= end || b.saturating_add(reserved_rows) <= start
                })
            })
        });
    if MEASURE_ONLY.with(|v| v.get()) || outside {
        SUPPRESSED.with(|v| v.set(v.get() + 1));
        return append_caption(vec![Line::empty(); reserved_rows]);
    }
    let enc = match encode(src, max_cols, max_rows, proto) {
        Some(Ok(e)) => e,
        Some(Err(e)) => return placeholder_inner(src, path_hint, Some(&e), width, theme, known_dims),
        None if DEGRADE.with(|d| d.get()) => {
            DEGRADED.with(|d| d.set(d.get() + 1));
            return placeholder_inner(src, path_hint, None, width, theme, known_dims);
        }
        None => {
            // still being prepared: its final rows, blank, so nothing moves when it arrives
            WAITED.with(|w| w.set(w.get() + 1));
            return append_caption(vec![Line::empty(); reserved_rows]);
        }
    };
    let mut lines = finish_encoded(&enc, proto, occurrence);
    let clipped_window = WINDOW.with(|window| {
        window.get().is_some_and(|(start, end)| {
            BASE_ROW.with(|base| {
                let b = base.get();
                b < start || b.saturating_add(enc.rows) > end
            })
        })
    });
    if clipped_window {
        SUPPRESSED.with(|v| v.set(v.get() + 1));
        for line in &mut lines {
            line.raw = None;
        }
    }
    append_caption(lines)
}

fn finish_encoded(enc: &Encoded, proto: Protocol, occurrence: Option<u32>) -> Vec<Line> {
    use std::fmt::Write;
    let up = enc.rows.saturating_sub(1);
    let mut raw = String::from("\r");
    if up > 0 {
        let _ = write!(raw, "\x1b[{up}A");
    }
    for sequence in enc.seqs.iter() {
        let located = if proto == Protocol::Kitty
            && let Some(id) = occurrence
            && let Some((header, data)) = sequence.split_once(';')
            && header.starts_with("\x1b_Ga=T,")
        {
            let header = header
                .split(',')
                .map(|field| if field.starts_with("i=") { format!("i={id}") } else { field.to_owned() })
                .collect::<Vec<_>>()
                .join(",");
            std::borrow::Cow::Owned(format!("{header};{data}"))
        } else {
            std::borrow::Cow::Borrowed(sequence.as_str())
        };
        super::out::allow_image(located.as_bytes());
        raw.push_str(&located);
    }
    match proto {
        // Sixel cursor position depends on whether the final graphics newline (`-`) fired.
        Protocol::Sixel => {
            if up > 0 || enc.seqs.last().is_some_and(|s| s.ends_with("-\x1b\\")) {
                raw.push_str("\r\x1b[1A");
            } else {
                raw.push('\r');
            }
        }
        _ if up > 0 => {
            let _ = write!(raw, "\x1b[{up}B");
        }
        _ => {}
    }
    let mut lines = vec![Line::empty(); enc.rows];
    if let Some(last) = lines.last_mut() {
        last.raw = Some(raw.into());
    }
    lines
}

/// Tests that change the global protocol / cell size hold this.
#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) mod tests;
