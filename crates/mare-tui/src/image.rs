//! Images in the terminal (SPEC §6.5.1): protocol detection, encoding and inline layout.
//!
//! - **protocols**, in order: Kitty graphics, iTerm2 inline images (OSC 1337), sixel; a one-line
//!   text placeholder otherwise (pi `packages/tui/src/terminal-image.ts`, MIT);
//! - **detection**: environment first (pi `detectCapabilitiesFromEnvironment`; tmux and Zellij
//!   off, herdr checked before the outer terminal's variables that leak into its panes), then the
//!   startup probe's XTVERSION / DA1 replies (Yazi `emulator.rs`: sixel = DA1 attribute 4);
//!   `mare.o.images_protocol` overrides;
//! - **encoding**: decode / scale with `image`; Kitty and iTerm2 get PNG (Kitty chunked 4096
//!   base64 bytes per APC, a stable image id per picture — pi `encodeKitty`); sixel is quantized
//!   with `quantette` (Wu) and encoded after Yazi `yazi-adapter/src/drivers/sixel.rs` (MIT);
//!   the work runs off the UI thread on at most 2 workers, deduplicated per picture, queued
//!   requests wait and are never dropped ([`super::image_queue`], after jcode
//!   `ui_inline_image.rs`); until a picture is ready its final rows are reserved blank (size from
//!   the file header, [`super::image_header`]) and the UI loop is woken when it is ([`ready`]);
//!   a block waits for its pictures at most 5 s before it commits ([`super::image_hold`]);
//!   results are kept in an LRU;
//! - **deletion**: a Kitty image that changes or leaves the live area is deleted by id
//!   ([`kitty_delete`], called from the frame diff); sixel / iTerm2 pictures are cell content
//!   and are overwritten by the redraw;
//! - **layout**: an image takes `rows` × `cols` cells (pi `calculateImageRows`: from the cell's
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
/// Cell size in pixels (pi's default 9×18 until the terminal reports one).
static CELL_PX: RwLock<(u32, u32)> = RwLock::new((9, 18));

/// Bumped when the protocol or the cell size changes: renders cached with pictures in them
/// (Markdown, tool-output previews, the streaming answer) hold the old pictures, so their keys
/// carry this and they are built again, queueing the pictures at the new size.
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn generation() -> u64 {
    GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

fn changed() {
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

/// What the environment says (pi `detectCapabilitiesFromEnvironment`). `Some(None)`: known to
/// have no usable protocol (multiplexers, terminals without one); `None`: unknown — the probe
/// decides.
pub fn detect_env(var: &dyn Fn(&str) -> Option<String>) -> Option<Protocol> {
    let lower = |k: &str| var(k).unwrap_or_default().to_ascii_lowercase();
    let (prog, term) = (lower("TERM_PROGRAM"), lower("TERM"));
    // image protocols are unreliable under tmux (pi :79); Zellij doesn't pass them (§8.1)
    if var("TMUX").is_some() || term.starts_with("tmux") || var("ZELLIJ").is_some() || term.starts_with("screen") {
        return Some(Protocol::None);
    }
    // herdr supports Kitty graphics; check it before the outer terminal's variables (pi :89-92)
    if prog == "herdr" || prog == "rex" {
        return Some(Protocol::Kitty);
    }
    if var("KITTY_WINDOW_ID").is_some() || prog == "kitty" || term.contains("kitty") {
        return Some(Protocol::Kitty);
    }
    if prog == "ghostty" || term.contains("ghostty") || var("GHOSTTY_RESOURCES_DIR").is_some() {
        return Some(Protocol::Kitty);
    }
    if var("WEZTERM_PANE").is_some() || prog == "wezterm" {
        return Some(Protocol::Kitty);
    }
    if prog == "warpterminal" || var("WARP_SESSION_ID").is_some() {
        return Some(Protocol::Kitty);
    }
    if var("ITERM_SESSION_ID").is_some() || prog == "iterm.app" {
        return Some(Protocol::Iterm2);
    }
    if prog == "apple_terminal" || prog == "vscode" || prog == "zed" || term == "linux" || term == "dumb" {
        return Some(Protocol::None);
    }
    None
}

/// Environment first, then the probe: XTVERSION names the terminal (Yazi `emulator.rs`), DA1
/// attribute 4 means sixel.
pub fn detect(var: &dyn Fn(&str) -> Option<String>, xtversion: Option<&str>, da1: &[u32]) -> Protocol {
    if let Some(p) = detect_env(var) {
        return p;
    }
    let v = xtversion.unwrap_or("").to_ascii_lowercase();
    if ["kitty", "ghostty", "wezterm", "konsole", "warp"].iter().any(|t| v.contains(t)) {
        return Protocol::Kitty;
    }
    if v.contains("iterm2") {
        return Protocol::Iterm2;
    }
    if da1.contains(&4) {
        return Protocol::Sixel;
    }
    Protocol::None
}

// ---- layout -------------------------------------------------------------------------------------

/// Cells an image of `w`×`h` pixels takes, fitted into `max_cols` × `max_rows` keeping its aspect
/// ratio (pi `calculateImageRows`). Never upscales past the image's own pixel size.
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

/// Kitty graphics (pi `encodeKitty`): PNG, base64 in 4096-byte chunks, `C=1` (cursor stays),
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

/// iTerm2 inline image (pi `encodeITerm2`): OSC 1337 File, size in cells, cursor not moved.
pub fn encode_iterm2(png: &[u8], cols: usize, rows: usize) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(png);
    format!(
        "\x1b]1337;File=inline=1;size={};width={cols};height={rows};preserveAspectRatio=1;doNotMoveCursor=1:{b64}\x07",
        png.len()
    )
}

/// Sixel, after Yazi `yazi-adapter/src/drivers/sixel.rs` (MIT): Wu quantization by `quantette`
/// (256 colors, index 0 transparent when the image has alpha), one run-length line per pixel row.
pub fn encode_sixel(img: &DynamicImage) -> Option<String> {
    use quantette::PaletteSize;
    use quantette::deps::palette::{Srgb, cast::ComponentsAs};
    use quantette::wu::{BinnerU8x3, WuU8x3};
    use std::fmt::Write as _;
    if img.width() == 0 || img.height() == 0 {
        return None;
    }
    let alpha = img.color().has_alpha();
    let rgb = img.to_rgb8();
    let rgba = img.to_rgba8();
    let colors: &[Srgb<u8>] = rgb.as_raw()[..(rgb.pixels().len() * 3)].components_as();
    let wu = WuU8x3::run_slice(colors, BinnerU8x3::rgb()).ok()?;
    let map = wu.color_map(PaletteSize::try_from(256u16 - alpha as u16).ok()?);
    let indices = {
        use quantette::color_map::IndexedColorMap as _;
        map.map_to_indices(colors)
    };
    let palette = map.into_palette().into_vec();
    let (w, h) = (img.width(), img.height());
    let mut s = String::with_capacity(indices.len());
    let _ = write!(s, "\x1bP9;1q\"1;1;{w};{h}");
    for (i, c) in palette.iter().enumerate() {
        let _ = write!(
            s,
            "#{};2;{};{};{}",
            i + alpha as usize,
            c.red as u16 * 100 / 255,
            c.green as u16 * 100 / 255,
            c.blue as u16 * 100 / 255
        );
    }
    for y in 0..h {
        let ch = (b'?' + (1 << (y % 6))) as char;
        let (mut last, mut repeat) = (0u8, 0usize);
        let flush = |s: &mut String, last: u8, repeat: usize| {
            if repeat > 1 {
                let _ = write!(s, "#{last}!{repeat}{ch}");
            } else {
                let _ = write!(s, "#{last}{ch}");
            }
        };
        for x in 0..w {
            let idx =
                if alpha && rgba.get_pixel(x, y)[3] == 0 { 0 } else { indices[(y * w + x) as usize] + alpha as u8 };
            if idx == last || repeat == 0 {
                (last, repeat) = (idx, repeat + 1);
                continue;
            }
            flush(&mut s, last, repeat);
            (last, repeat) = (idx, 1);
        }
        flush(&mut s, last, repeat);
        s.push('$');
        if y % 6 == 5 {
            s.push('-');
        }
    }
    s.push_str("\x1b\\");
    Some(s)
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

/// Delete the placement of a Kitty image that left the live area or changed there (SPEC
/// §6.5.1: by id; `q=2` keeps the terminal quiet). Registered with the write exit like every
/// core image sequence.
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
}

impl Source {
    fn label(&self) -> String {
        match self {
            Self::Path(p) => std::path::Path::new(p)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| p.clone()),
            Self::Bytes(b) => format!("{} bytes", b.len()),
        }
    }
    fn load(&self) -> Result<DynamicImage, String> {
        let bytes: Vec<u8> = match self {
            Self::Path(p) => {
                let meta = std::fs::metadata(p).map_err(|e| e.to_string())?;
                if meta.len() > MAX_FILE {
                    return Err("too large".into());
                }
                std::fs::read(p).map_err(|e| e.to_string())?
            }
            Self::Bytes(b) => b.to_vec(),
        };
        let reader =
            image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().map_err(|e| e.to_string())?;
        let (w, h) = reader.into_dimensions().map_err(|e| e.to_string())?;
        if w as u64 * h as u64 > MAX_PIXELS * 4 {
            return Err(format!("{w}×{h} is too large"));
        }
        let bytes = match self {
            Self::Path(p) => std::fs::read(p).map_err(|e| e.to_string())?,
            Self::Bytes(b) => b.to_vec(),
        };
        image::load_from_memory(&bytes).map_err(|e| e.to_string())
    }
}

/// Encoded image for one (source, size, protocol): cached, since nodes re-render every frame.
#[derive(Clone)]
struct Encoded {
    rows: usize,
    seqs: Arc<[String]>,
}

/// One prepared picture: source, size limits, protocol and cell size — the id the cache and the
/// preprocessing queue deduplicate by.
type CacheKey = (Source, usize, usize, Protocol, (u32, u32));
type Done = Result<Encoded, String>;
static CACHE: Mutex<Option<lru::LruCache<CacheKey, Done>>> = Mutex::new(None);
const CACHE_MAX: std::num::NonZeroUsize = std::num::NonZeroUsize::new(32).unwrap();

fn cached(key: &CacheKey) -> Option<Done> {
    CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|c| c.get(key).cloned())
}

// ---- preprocessing (SPEC §6.7, jcode `ui_inline_image.rs`; the queue is [`super::image_queue`]) --
//
// The draw path never decodes: a picture that isn't in the cache is queued and keeps its final
// rows blank until a worker has prepared it; the worker stores it and wakes the UI loop
// ([`ready`]), whose next frame draws it. Every key carries the cell size and the size limits, so
// a resize that changes them queues the new size instead of reusing an old encoding.

/// Pictures prepared at once.
const WORKERS: usize = 2;

static QUEUE: LazyLock<super::image_queue::Queue<CacheKey, Done>> = LazyLock::new(|| {
    super::image_queue::Queue::new(
        WORKERS,
        |key| std::panic::catch_unwind(|| prepare(key)).unwrap_or_else(|_| Err("decode failed".into())),
        |key, res| {
            // least recently used out (a picture on screen is hit every frame and stays)
            CACHE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert_with(|| lru::LruCache::new(CACHE_MAX))
                .put(key.clone(), res.clone());
            ready_notify().notify_one();
        },
    )
});

static READY: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();

fn ready_notify() -> &'static tokio::sync::Notify {
    READY.get_or_init(tokio::sync::Notify::new)
}

/// Resolves when a queued picture has been prepared: the UI loop draws a frame (a wake-up that
/// arrives while nobody waits is kept for the next wait, so none is lost).
pub async fn ready() {
    ready_notify().notified().await
}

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

/// The prepared picture, or `None` while it is queued (then it is queued now, at most once).
fn encode(src: &Source, max_cols: usize, max_rows: usize, proto: Protocol) -> Option<Done> {
    let key = (src.clone(), max_cols, max_rows, proto, cell_px());
    if let Some(v) = cached(&key) {
        return Some(v);
    }
    let job = QUEUE.submit(key);
    if BLOCKING.with(|b| b.get()) {
        return Some(job.wait());
    }
    // finished between the look and the submit
    job.get()
}

fn prepare(key: &CacheKey) -> Done {
    let (src, max_cols, max_rows, proto, (cw, ch)) = key;
    let (max_cols, max_rows, proto, cw, ch) = (*max_cols, *max_rows, *proto, *cw, *ch);
    (|| {
        let img = src.load()?;
        #[cfg(test)]
        tests::gate(src);
        // the same layout the reserved area had (from the header's size)
        let (cols, rows) = fit_in(img.width(), img.height(), max_cols, max_rows, (cw, ch));
        // pixels the cells hold: never send more than that (and never more than the cap)
        let mut tw = (cols as u32 * cw).min(img.width());
        let mut th = (rows as u32 * ch).min(img.height());
        let mut out = None;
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
                out = Some(seqs);
                break;
            }
            // over the byte cap: halve the pixels and try again
            tw = (tw / 2).max(1);
            th = (th / 2).max(1);
        }
        let seqs = out.ok_or("too large to send")?;
        Ok(Encoded { rows, seqs: seqs.into() })
    })()
}

/// Narrowest room (cells) a picture is drawn in; narrower gets the text placeholder (Kimi
/// `image-thumbnail.ts:71-75`).
pub const MIN_COLS: usize = 4;

/// The text shown when there's no protocol or the image can't be loaded (pi's fallback).
pub fn placeholder(src: &Source, note: Option<&str>, width: usize, theme: &Theme) -> Vec<Line> {
    let mut t = format!("[image: {}", src.label());
    if let Some(n) = note {
        t.push_str(" — ");
        t.push_str(n);
    }
    t.push(']');
    vec![super::style::truncate_line(&Line::new(vec![Span::styled(t, theme.fg("md.image"))]), width)]
}

/// An image as layout lines (`mare.ui.image`, Markdown images, the `images` plugin).
pub fn render(src: &Source, max_rows: usize, max_cols: usize, width: usize, theme: &Theme) -> Vec<Line> {
    use std::fmt::Write as _;
    let proto = protocol();
    let (max_cols, max_rows) = (max_cols.min(width).max(1), max_rows.max(1));
    if proto == Protocol::None || max_cols < MIN_COLS {
        return placeholder(src, None, width, theme);
    }
    // the size from the header (no decode): unreadable means it can't be drawn
    let Some((w, h)) = super::image_header::dimensions(src) else {
        return placeholder(src, None, width, theme);
    };
    if w as u64 * h as u64 > MAX_PIXELS * 4 {
        return placeholder(src, Some(&format!("{w}×{h} is too large")), width, theme);
    }
    let enc = match encode(src, max_cols, max_rows, proto) {
        Some(Ok(e)) => e,
        Some(Err(e)) => return placeholder(src, Some(&e), width, theme),
        None if DEGRADE.with(|d| d.get()) => {
            DEGRADED.with(|d| d.set(d.get() + 1));
            return placeholder(src, None, width, theme);
        }
        None => {
            // still being prepared: its final rows, blank, so nothing moves when it arrives
            // (pi `image.ts:98-111`, jcode `ui_inline_image.rs:990-997`)
            WAITED.with(|w| w.set(w.get() + 1));
            return vec![Line::empty(); fit_in(w, h, max_cols, max_rows, cell_px()).1];
        }
    };
    let up = enc.rows.saturating_sub(1);
    let mut raw = String::from("\r");
    if up > 0 {
        let _ = write!(raw, "\x1b[{up}A");
    }
    for s in enc.seqs.iter() {
        super::out::allow_image(s.as_bytes());
        raw.push_str(s);
    }
    match proto {
        // the terminal leaves the cursor on the row below the image
        Protocol::Sixel => raw.push_str("\r\x1b[1A"),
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
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    #[test]
    fn detection_follows_env_then_probe() {
        assert_eq!(detect(&env(&[("KITTY_WINDOW_ID", "1")]), None, &[]), Protocol::Kitty);
        // tmux / Zellij off even inside kitty; herdr wins over leaked outer variables
        assert_eq!(detect(&env(&[("KITTY_WINDOW_ID", "1"), ("TMUX", "x")]), None, &[]), Protocol::None);
        assert_eq!(detect(&env(&[("ZELLIJ", "0")]), None, &[4]), Protocol::None);
        assert_eq!(detect(&env(&[("TERM_PROGRAM", "herdr"), ("ITERM_SESSION_ID", "w")]), None, &[]), Protocol::Kitty);
        assert_eq!(detect(&env(&[("TERM_PROGRAM", "iTerm.app")]), None, &[]), Protocol::Iterm2);
        // unknown terminal: XTVERSION, then DA1 attribute 4 (sixel)
        assert_eq!(detect(&env(&[]), Some("WezTerm 20240203"), &[]), Protocol::Kitty);
        assert_eq!(detect(&env(&[]), Some("foot(1.16)"), &[62, 4, 22]), Protocol::Sixel);
        assert_eq!(detect(&env(&[]), None, &[62, 22]), Protocol::None);
    }

    #[test]
    fn fit_keeps_aspect_and_limits() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_cell_px(9, 18);
        // 90×90 px at 9×18 cells: 10 cols × 5 rows
        assert_eq!(fit(90, 90, 80, 20), (10, 5));
        // wide image limited by columns, tall image by rows
        assert_eq!(fit(9000, 900, 40, 20).0, 40);
        assert_eq!(fit(90, 9000, 40, 10).1, 10);
    }

    fn tiny() -> Vec<u8> {
        let mut img = image::RgbaImage::new(4, 4);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgba([(x * 60) as u8, (y * 60) as u8, 128, 255]);
        }
        png_bytes(&DynamicImage::ImageRgba8(img)).unwrap()
    }

    #[test]
    fn kitty_chunks_and_ids() {
        let png = tiny();
        let one = encode_kitty(&png, 2, 1, 7);
        assert_eq!(one.len(), 1);
        assert!(one[0].starts_with("\x1b_Ga=T,f=100,q=2,C=1,c=2,r=1,i=7,p=1;") && one[0].ends_with("\x1b\\"));
        let big = vec![0u8; 10_000];
        let chunks = encode_kitty(&big, 3, 2, 9);
        assert!(chunks.len() > 1);
        assert!(chunks[0].contains(",m=1;") && chunks.last().unwrap().starts_with("\x1b_Gm=0;"));
        assert_eq!(image_id(&png), image_id(&png));
    }

    #[test]
    fn iterm2_and_sixel_sequences() {
        let png = tiny();
        let it = encode_iterm2(&png, 2, 1);
        assert!(it.starts_with("\x1b]1337;File=inline=1;") && it.contains("doNotMoveCursor=1") && it.ends_with('\x07'));
        let img = image::load_from_memory(&png).unwrap();
        let sx = encode_sixel(&img).unwrap();
        assert!(sx.starts_with("\x1bP9;1q\"1;1;4;4") && sx.ends_with("\x1b\\"));
    }

    #[test]
    fn placeholder_without_protocol_and_rows_with_one() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        let dir = std::env::temp_dir().join(format!("mare-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.png");
        std::fs::write(&p, tiny()).unwrap();
        let src = Source::Path(p.to_string_lossy().to_string());
        set_protocol(Protocol::None);
        let ph = render(&src, 10, 40, 40, &t);
        assert_eq!(ph.len(), 1);
        assert_eq!(ph[0].plain(), "[image: t.png]");
        set_cell_px(2, 2); // a 4×4 image → 2×2 cells
        set_protocol(Protocol::Kitty);
        let lines = {
            let _b = blocking();
            render(&src, 10, 40, 40, &t)
        };
        assert_eq!(lines.len(), 2);
        let raw = lines[1].raw.as_deref().unwrap();
        assert!(raw.starts_with("\r\x1b[1A\x1b_G") && raw.ends_with("\x1b\\\x1b[1B"), "{raw:?}");
        assert!(super::super::out::image_allowed(&raw.as_bytes()[5..raw.len() - 4]));
        set_protocol(Protocol::None);
        set_cell_px(9, 18);
    }

    /// Byte snapshots of what each protocol writes for a fixed 4×4 picture in 2×2 cells (SPEC
    /// §6.5.1 tests): cursor moves, the sequence itself, and the move back.
    #[test]
    fn protocol_bytes_snapshots() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        set_cell_px(2, 2);
        let src = Source::Bytes(tiny().into());
        for proto in [Protocol::Kitty, Protocol::Iterm2, Protocol::Sixel] {
            set_protocol(proto);
            let lines = {
                let _b = blocking();
                render(&src, 10, 40, 40, &t)
            };
            assert_eq!(lines.len(), 2, "{proto:?}: 2 rows reserved");
            assert!(lines[0].raw.is_none() && lines[0].plain().is_empty());
            let raw = lines[1].raw.as_deref().unwrap();
            insta::assert_snapshot!(format!("bytes_{}", proto.name()), format!("{raw:?}"));
        }
        set_protocol(Protocol::None);
        set_cell_px(9, 18);
    }

    #[test]
    fn kitty_ids_are_read_back_from_placements_only() {
        let png = tiny();
        let seqs = encode_kitty(&png, 2, 1, 42).concat();
        assert_eq!(kitty_ids(&format!("\r\x1b[1A{seqs}\x1b[1B")).collect::<Vec<_>>(), [42]);
        assert_eq!(kitty_ids(&kitty_delete(42)).count(), 0);
        let chunked = encode_kitty(&vec![0u8; 10_000], 3, 2, 9).concat();
        assert_eq!(kitty_ids(&chunked).collect::<Vec<_>>(), [9]);
    }

    /// Wait (bounded) until the queue has prepared `src` at this size: draw frames the way the UI
    /// loop does after [`ready`] until the placeholder is gone.
    fn render_when_ready(src: &Source, max_rows: usize, max_cols: usize) -> Vec<Line> {
        let t = Theme::default();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let before = waited();
            let lines = render(src, max_rows, max_cols, max_cols, &t);
            if waited() == before {
                return lines;
            }
            assert!(std::time::Instant::now() < end, "never prepared");
            std::thread::yield_now();
        }
    }

    // ---- a controllable worker: pictures tagged `gated` wait in `prepare` until the gate opens

    static GATE: Mutex<bool> = Mutex::new(false);
    static GATE_CV: std::sync::Condvar = std::sync::Condvar::new();

    /// Called by `prepare` after decoding (tests only).
    pub(super) fn gate(src: &Source) {
        if let Source::Bytes(b) = src
            && b.ends_with(b"gated")
        {
            let g = GATE.lock().unwrap_or_else(|e| e.into_inner());
            drop(GATE_CV.wait_while(g, |closed| *closed).unwrap_or_else(|e| e.into_inner()));
        }
    }

    /// Closes the gate; dropping it opens it again.
    struct Closed;
    fn close_gate() -> Closed {
        *GATE.lock().unwrap() = true;
        Closed
    }
    impl Drop for Closed {
        fn drop(&mut self) {
            *GATE.lock().unwrap_or_else(|e| e.into_inner()) = false;
            GATE_CV.notify_all();
        }
    }

    /// A `w`×`h` PNG of its own (`tag` follows IEND, so no other test has it cached).
    fn pic(w: u32, h: u32, tag: &str) -> Source {
        let img = image::RgbaImage::from_fn(w, h, |x, y| {
            image::Rgba([(x as u8).wrapping_mul(9), (y as u8).wrapping_mul(7), 99, 255])
        });
        let mut png = png_bytes(&DynamicImage::ImageRgba8(img)).unwrap();
        png.extend_from_slice(tag.as_bytes());
        Source::Bytes(png.into())
    }

    /// While a picture is being prepared its final rows are reserved, blank (from the header's
    /// size, before any decode); the prepared picture takes exactly those rows, so nothing on
    /// screen moves when it arrives (pi `image.ts:98-111`, jcode `ui_inline_image.rs:990-997`).
    #[test]
    fn the_reserved_rows_are_the_final_rows() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        set_protocol(Protocol::Kitty);
        let cases =
            [(4, 4, (2, 2), 10, 40), (90, 30, (9, 18), 20, 8), (40, 200, (3, 7), 6, 30), (500, 77, (8, 16), 9, 12)];
        for (n, (w, h, (cw, ch), max_rows, max_cols)) in cases.into_iter().enumerate() {
            set_cell_px(cw, ch);
            let src = pic(w, h, &format!("reserve-{n}-gated"));
            let reserved = {
                let _closed = close_gate();
                let before = waited();
                let r = render(&src, max_rows, max_cols, max_cols, &t);
                assert_eq!(waited(), before + 1, "case {n}: still being prepared");
                r
            };
            assert!(reserved.iter().all(|l| l.raw.is_none() && l.plain().is_empty()), "case {n}: blank");
            let fin = render_when_ready(&src, max_rows, max_cols);
            assert_eq!(reserved.len(), fin.len(), "case {n}: {w}×{h} at {cw}×{ch}");
            assert!(fin.last().unwrap().raw.is_some());
        }
        set_protocol(Protocol::None);
        set_cell_px(9, 18);
    }

    /// One text line instead of reserved rows when the header can't be read, the room is too
    /// narrow, or there's no protocol — none of them waits for anything.
    #[test]
    fn unreadable_narrow_or_no_protocol_is_one_text_line() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        set_cell_px(2, 2);
        set_protocol(Protocol::Kitty);
        let before = unsettled();
        let garbage = Source::Bytes(b"no header here".to_vec().into());
        let l = render(&garbage, 10, 40, 40, &t);
        assert_eq!((l.len(), l[0].plain().as_str()), (1, "[image: 14 bytes]"));
        let l = render(&pic(40, 40, "narrow"), 10, MIN_COLS - 1, 40, &t);
        assert!(l.len() == 1 && l[0].plain().starts_with("[image: "));
        set_protocol(Protocol::None);
        let l = render(&pic(40, 40, "none"), 10, 40, 40, &t);
        assert!(l.len() == 1 && l[0].plain().starts_with("[image: "));
        assert_eq!(unsettled(), before);
        set_cell_px(9, 18);
    }

    /// The draw path doesn't decode (SPEC §6.7): once the queue has stored a picture, the next
    /// draw has its rows; the same picture at a new cell size is queued again, never the old
    /// encoding; the scrollback rebuild waits in place.
    #[test]
    fn a_picture_is_requeued_at_a_new_cell_size() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        set_cell_px(2, 2);
        set_protocol(Protocol::Kitty);
        let src = pic(4, 4, "resize");
        let lines = render_when_ready(&src, 10, 40);
        assert_eq!(lines.len(), 2, "4×4 px at 2×2 cells");
        assert!(lines[1].raw.as_deref().unwrap().contains("c=2,r=2,"));
        // a cell-size change: a new key, prepared again at the new size
        set_cell_px(4, 4);
        let lines = render_when_ready(&src, 10, 40);
        assert_eq!(lines.len(), 1, "4×4 px at 4×4 cells");
        assert!(lines[0].raw.as_deref().unwrap().contains("c=1,r=1,"));
        set_cell_px(1, 1);
        let before = waited();
        let lines = {
            let _b = blocking();
            render(&src, 10, 40, 40, &t)
        };
        assert_eq!((waited(), lines.len()), (before, 4));
        set_protocol(Protocol::None);
        set_cell_px(9, 18);
    }

    /// Committing (SPEC §6.5.1): a block waits for its pictures up to the limit, then is drawn
    /// with text for the ones not ready and committed; a picture that fails is text at once.
    #[test]
    fn a_failed_or_late_picture_is_text_and_the_block_commits() {
        use super::super::image_hold::{Hold, set_wait_limit};
        use std::time::{Duration, Instant};
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        set_cell_px(2, 2);
        set_protocol(Protocol::Kitty);
        // late: the worker is held; under the limit the block stays live with its rows reserved
        let late = pic(4, 4, "late-gated");
        let mut hold = Hold::default();
        let closed = close_gate();
        set_wait_limit(Duration::from_secs(3600));
        let t0 = Instant::now();
        let (l, done) = hold.draw(1, t0, || render(&late, 10, 40, 40, &t));
        assert!(!done && l.len() == 2 && l.iter().all(|l| l.plain().is_empty()));
        let (_, done) = hold.draw(1, t0 + Duration::from_secs(10), || render(&late, 10, 40, 40, &t));
        assert!(!done, "within the limit");
        // past the limit: text, and it may commit
        set_wait_limit(Duration::from_millis(50));
        let (l, done) = hold.draw(1, t0 + Duration::from_secs(10), || render(&late, 10, 40, 40, &t));
        assert!(done, "past the limit");
        assert_eq!(l.len(), 1);
        assert!(l[0].plain().starts_with("[image: "));
        // the wait is per block: another block starts its own
        let (_, done) = hold.draw(2, t0 + Duration::from_secs(10), || render(&late, 10, 40, 40, &t));
        assert!(!done);
        drop(closed);
        // it was still prepared in the background
        assert_eq!(render_when_ready(&late, 10, 40).len(), 2);
        // failed: the header reads, the pixels don't decode — text with the reason, no wait
        let broken = {
            let Source::Bytes(b) = pic(4, 4, "") else { unreachable!() };
            let mut b = b.to_vec();
            let n = b.len();
            for x in &mut b[n - 20..n - 12] {
                *x ^= 0xff;
            }
            Source::Bytes(b.into())
        };
        set_wait_limit(Duration::from_secs(3600));
        let end = Instant::now() + Duration::from_secs(60);
        let l = loop {
            let (l, done) = hold.draw(3, Instant::now(), || render(&broken, 10, 40, 40, &t));
            if done {
                break l;
            }
            assert!(Instant::now() < end, "never failed");
            std::thread::yield_now();
        };
        assert_eq!(l.len(), 1);
        assert!(l[0].plain().starts_with("[image: ") && l[0].plain().contains(" — "), "{:?}", l[0].plain());
        set_wait_limit(Duration::from_secs(5));
        set_protocol(Protocol::None);
        set_cell_px(9, 18);
    }

    /// More pictures in one block than the encode cache holds keep evicting each other, so the
    /// block never has them all at once: the limit still lets it commit.
    #[test]
    fn a_block_with_more_pictures_than_the_cache_commits() {
        use super::super::image_hold::{Hold, set_wait_limit};
        use std::time::{Duration, Instant};
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        set_cell_px(2, 2);
        set_protocol(Protocol::Kitty);
        let srcs: Vec<Source> = (0..CACHE_MAX.get() + 8).map(|n| pic(4, 4, &format!("many-{n}"))).collect();
        set_wait_limit(Duration::from_millis(200));
        let mut hold = Hold::default();
        let end = Instant::now() + Duration::from_secs(60);
        let lines = loop {
            let (l, done) = hold
                .draw(7, Instant::now(), || srcs.iter().flat_map(|s| render(s, 10, 40, 40, &t)).collect::<Vec<_>>());
            if done {
                break l;
            }
            assert!(Instant::now() < end, "never committed");
            std::thread::yield_now();
        };
        // every picture is there: drawn, or one text line
        let text = lines.iter().filter(|l| l.plain().starts_with("[image: ")).count();
        let drawn = lines.iter().filter(|l| l.raw.is_some()).count();
        assert_eq!(text + drawn, srcs.len());
        set_wait_limit(Duration::from_secs(5));
        set_protocol(Protocol::None);
        set_cell_px(9, 18);
    }

    /// Many pictures drawn in one frame are all queued, none dropped, and all of them arrive.
    #[test]
    fn a_burst_of_pictures_all_arrive() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::default();
        set_cell_px(2, 2);
        set_protocol(Protocol::Kitty);
        let srcs: Vec<Source> = (0..8).map(|n| pic(4, 4, &format!("burst-{n}"))).collect();
        for s in &srcs {
            render(s, 10, 40, 40, &t);
        }
        for s in &srcs {
            assert_eq!(render_when_ready(s, 10, 40).len(), 2);
        }
        set_protocol(Protocol::None);
        set_cell_px(9, 18);
    }
}
