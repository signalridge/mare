//! Windows startup probe (SPEC §6.4.1 能力探测): the batched startup probe reads stdin directly,
//! which is Unix-only, so the terminal's default background (OSC 11, for flavor = "auto" and the
//! palette blend) is asked through the raw console handles: virtual-terminal input is switched on
//! for the query, the reply is read under one deadline, and a console without OSC 10/11 falls
//! back to its default colors from the screen buffer's color table.
//!
//! Ported from Codex `codex-rs/tui/src/terminal_probe.rs` (the `#[cfg(windows)] mod imp`, from
//! line 566; Copyright 2025 OpenAI, Apache-2.0 — see THIRD_PARTY_NOTICES.md).

use std::time::Duration;

/// `(fg, bg)` default colors from a console color table and screen-buffer attributes (pure).
pub fn decode_console_default_colors(attributes: u16, table: &[u32; 16]) -> ([u8; 3], [u8; 3]) {
    let fg = (attributes & 0x0f) as usize;
    let bg = ((attributes >> 4) & 0x0f) as usize;
    (decode_color_ref(table[fg]), decode_color_ref(table[bg]))
}

fn decode_color_ref(c: u32) -> [u8; 3] {
    [(c & 0xff) as u8, ((c >> 8) & 0xff) as u8, ((c >> 16) & 0xff) as u8]
}

/// The terminal's background color, if it can be found within `timeout`.
pub fn background(timeout: Duration) -> Option<[u8; 3]> {
    #[cfg(windows)]
    {
        imp::background(timeout)
    }
    #[cfg(not(windows))]
    {
        let _ = timeout;
        None
    }
}

#[cfg(windows)]
mod imp {
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
    use windows_sys::Win32::System::Console::{
        CONSOLE_SCREEN_BUFFER_INFOEX, ENABLE_VIRTUAL_TERMINAL_INPUT, GetConsoleMode, GetConsoleScreenBufferInfoEx,
        GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
    };
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    pub fn background(timeout: Duration) -> Option<[u8; 3]> {
        let output = std_handle(STD_OUTPUT_HANDLE)?;
        if let Some(input) = std_handle(STD_INPUT_HANDLE)
            && let Some(bg) = query_osc(input, output, timeout)
        {
            return Some(bg);
        }
        console_default(output)
    }

    fn std_handle(kind: u32) -> Option<HANDLE> {
        // SAFETY: plain handle lookup
        let h = unsafe { GetStdHandle(kind) };
        (!h.is_null() && h != INVALID_HANDLE_VALUE).then_some(h)
    }

    struct VtInput {
        handle: HANDLE,
        original: u32,
    }

    impl VtInput {
        fn enable(handle: HANDLE) -> Option<Self> {
            let mut original = 0;
            // SAFETY: console mode get/set on a console handle; restored on drop
            unsafe {
                if GetConsoleMode(handle, &mut original) == 0 {
                    return None;
                }
                if SetConsoleMode(handle, original | ENABLE_VIRTUAL_TERMINAL_INPUT) == 0 {
                    return None;
                }
            }
            Some(Self { handle, original })
        }
    }

    impl Drop for VtInput {
        fn drop(&mut self) {
            // SAFETY: restoring the mode we read
            unsafe {
                SetConsoleMode(self.handle, self.original);
            }
        }
    }

    fn query_osc(input: HANDLE, output: HANDLE, timeout: Duration) -> Option<[u8; 3]> {
        let _vt = VtInput::enable(input)?;
        write_all(output, b"\x1B]10;?\x1B\\\x1B]11;?\x1B\\")?;
        let deadline = Instant::now() + timeout;
        let mut buf = Vec::new();
        loop {
            if let Some(bg) = crate::term_input::parse_osc11(&String::from_utf8_lossy(&buf)) {
                return Some(bg);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let ms = deadline.saturating_duration_since(now).as_millis().min(u32::MAX as u128) as u32;
            // SAFETY: waiting on / reading from the console input handle
            match unsafe { WaitForSingleObject(input, ms) } {
                WAIT_OBJECT_0 => {
                    let mut chunk = [0u8; 256];
                    let mut read = 0;
                    if unsafe {
                        ReadFile(input, chunk.as_mut_ptr().cast(), chunk.len() as u32, &mut read, std::ptr::null_mut())
                    } == 0
                    {
                        return None;
                    }
                    buf.extend_from_slice(&chunk[..read as usize]);
                }
                WAIT_TIMEOUT => return None,
                _ => return None,
            }
        }
    }

    fn console_default(output: HANDLE) -> Option<[u8; 3]> {
        // SAFETY: zeroed out-struct with its size set, as the API requires
        let mut info = unsafe { std::mem::zeroed::<CONSOLE_SCREEN_BUFFER_INFOEX>() };
        info.cbSize = std::mem::size_of::<CONSOLE_SCREEN_BUFFER_INFOEX>() as u32;
        if unsafe { GetConsoleScreenBufferInfoEx(output, &mut info) } == 0 {
            return None;
        }
        Some(super::decode_console_default_colors(info.wAttributes, &info.ColorTable).1)
    }

    fn write_all(handle: HANDLE, mut bytes: &[u8]) -> Option<()> {
        while !bytes.is_empty() {
            let mut written = 0;
            // SAFETY: writing a byte buffer to the console output handle
            let ok = unsafe {
                WriteFile(
                    handle,
                    bytes.as_ptr().cast(),
                    bytes.len().min(u32::MAX as usize) as u32,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || written == 0 {
                return None;
            }
            bytes = &bytes[written as usize..];
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> [u32; 16] {
        [
            0x00000000, 0x00000080, 0x00008000, 0x00008080, 0x00800000, 0x00800080, 0x00808000, 0x00c0c0c0, 0x00808080,
            0x000000ff, 0x0000ff00, 0x0000ffff, 0x00ff0000, 0x00ff00ff, 0x00ffff00, 0x00ffffff,
        ]
    }

    #[test]
    fn console_colors_decode_attribute_indices_and_colorref_byte_order() {
        // (Codex terminal_probe tests)
        assert_eq!(decode_console_default_colors(0x21, &table()), ([128, 0, 0], [0, 128, 0]));
        assert_eq!(decode_console_default_colors(0xe9, &table()), ([255, 0, 0], [0, 255, 255]));
        let mut t = table();
        t[3] = 0x00112233;
        t[4] = 0x00aabbcc;
        assert_eq!(decode_console_default_colors(0x43, &t), ([0x33, 0x22, 0x11], [0xcc, 0xbb, 0xaa]));
    }
}
