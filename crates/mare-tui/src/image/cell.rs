//! The size of a terminal cell in pixels.

use std::sync::RwLock;

const DEFAULT_CELL_PX: (u32, u32) = (9, 18);
static CELL_PX: RwLock<(u32, u32)> = RwLock::new(DEFAULT_CELL_PX);

pub fn set_cell_px(w: u32, h: u32) {
    if w > 0 && h > 0 && std::mem::replace(&mut *CELL_PX.write().unwrap_or_else(|e| e.into_inner()), (w, h)) != (w, h) {
        super::changed();
    }
}

/// The terminal's cell size is not known any more.
pub fn reset_cell_px() {
    set_cell_px(DEFAULT_CELL_PX.0, DEFAULT_CELL_PX.1);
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
