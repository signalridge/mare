//! Windows console input records as the virtual-terminal byte stream the shared decoder reads.
//!
//! `termina`'s Windows reader parses console records into key events itself and drops the Kitty
//! CSI-u `base_layout_key` (the third colon-separated code point in `CSI code:shifted:base;mods u`)
//! before mare sees the event. The console already turns keys and mouse reports into the same
//! escape sequences a Unix terminal sends, so reading those characters and feeding them to
//! [`crate::live_input::LiveDecoder`] keeps the base key intact on Windows too.

use crate::tty::WindowSize;

/// Windows virtual key code for Alt (`VK_MENU`); Alt+numpad composition emits its composed UTF-16
/// character on the `VK_MENU` key-release record.
const VK_MENU: u16 = 0x12;

/// One console input event, reduced to what the byte decoder needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConsoleRecord {
    /// A key event; `unit` is the UTF-16 code unit the console produced.
    Key { down: bool, vk: u16, unit: u16, repeat: u16 },
    /// The console window or buffer size changed; the record's buffer size is the fallback when
    /// the viewport cannot be queried.
    Resize { cols: u16, rows: u16 },
}

/// Turns console records into the UTF-8 bytes a terminal would send.
#[derive(Default)]
pub(crate) struct ConsoleDecoder {
    /// a high surrogate that ended the last read, waiting for its low half
    pending_surrogate: u16,
}

impl ConsoleDecoder {
    pub(crate) fn reset(&mut self) {
        self.pending_surrogate = 0;
    }

    fn push_units(&mut self, units: &[u16], bytes: &mut Vec<u8>) {
        let mut all = Vec::with_capacity(units.len() + 1);
        let pending = std::mem::take(&mut self.pending_surrogate);
        if pending != 0 {
            all.push(pending);
        }
        all.extend_from_slice(units);
        if let Some(&last) = all.last()
            && (0xD800..0xDC00).contains(&last)
        {
            all.pop();
            self.pending_surrogate = last;
        }
        for character in char::decode_utf16(all) {
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(character.unwrap_or(char::REPLACEMENT_CHARACTER).encode_utf8(&mut buf).as_bytes());
        }
    }
}

/// Decodes console records in order into bytes and window-size changes at their byte offset in
/// `bytes` (0 = before the first byte). Keeping the offsets preserves the record order between
/// input and resize events.
pub(crate) fn decode_records(
    decoder: &mut ConsoleDecoder,
    records: &[ConsoleRecord],
    bytes: &mut Vec<u8>,
    resizes: &mut Vec<(usize, WindowSize)>,
) {
    let mut units = Vec::new();
    for record in records {
        match *record {
            ConsoleRecord::Key { down, vk, unit, repeat } => {
                // Releases and textless keys (NUL included, as the console sends it for a key
                // that inserts nothing) carry no byte for the terminal stream, except Windows
                // console Alt+numpad composition emits its composed UTF-16 unit on `VK_MENU` release.
                if unit == 0 || (!down && vk != VK_MENU) {
                    continue;
                }
                units.extend(std::iter::repeat_n(unit, usize::from(repeat.max(1))));
            }
            ConsoleRecord::Resize { cols, rows } => {
                if !units.is_empty() {
                    decoder.push_units(&units, bytes);
                    units.clear();
                }
                resizes.push((bytes.len(), WindowSize { cols, rows, pixel_width: None, pixel_height: None }));
            }
        }
    }
    if !units.is_empty() {
        decoder.push_units(&units, bytes);
    }
}

#[cfg(windows)]
pub(crate) use imp::{ConsoleInput, ConsoleWaker};

#[cfg(windows)]
mod imp {
    use super::{ConsoleDecoder, ConsoleRecord, decode_records};
    use crate::tty::WindowSize;
    use std::io::{self, IsTerminal as _};
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use std::ptr::null;
    use std::sync::Arc;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{HANDLE, WAIT_FAILED, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Console::{
        GetNumberOfConsoleInputEvents, GetStdHandle, INPUT_RECORD, KEY_EVENT, ReadConsoleInputW, STD_INPUT_HANDLE,
        WINDOW_BUFFER_SIZE_EVENT,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
    };

    /// Input records read at a time.
    const RECORDS_MAX: usize = 256;

    fn check(result: i32) -> io::Result<()> {
        if result == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// Milliseconds for a Windows wait, rounded up; `INFINITE` for `None`.
    fn millis(timeout: Option<Duration>) -> u32 {
        timeout.map_or(INFINITE, |timeout| timeout.as_nanos().div_ceil(1_000_000).min(u128::from(INFINITE - 1)) as u32)
    }

    /// Whether a waitable handle is signaled now. A zero-time wait consumes nothing from a console
    /// input handle.
    fn is_set(handle: HANDLE) -> bool {
        // SAFETY: a zero-time wait only inspects the handle.
        unsafe { WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 }
    }

    /// The console input handle `termina` opened: stdin when it is a terminal, else `CONIN$`.
    enum Handle {
        Std,
        File(std::fs::File),
    }

    impl Handle {
        fn open() -> io::Result<Self> {
            if io::stdin().is_terminal() {
                Ok(Self::Std)
            } else {
                Ok(Self::File(std::fs::OpenOptions::new().read(true).write(true).open("CONIN$")?))
            }
        }

        fn raw(&self) -> HANDLE {
            match self {
                Self::Std => {
                    // SAFETY: plain handle lookup.
                    unsafe { GetStdHandle(STD_INPUT_HANDLE) }
                }
                Self::File(file) => file.as_raw_handle(),
            }
        }
    }

    /// Reads queued console records as the VT byte stream a terminal would send.
    pub(crate) struct ConsoleInput {
        handle: Handle,
        decoder: ConsoleDecoder,
    }

    impl ConsoleInput {
        pub(crate) fn open() -> io::Result<Self> {
            Ok(Self { handle: Handle::open()?, decoder: ConsoleDecoder::default() })
        }

        pub(crate) fn reset(&mut self) {
            self.decoder.reset();
        }

        /// Appends the records already queued to `bytes`/`resizes`. `false` when no input is
        /// ready.
        pub(crate) fn read(&mut self, bytes: &mut Vec<u8>, resizes: &mut Vec<(usize, WindowSize)>) -> io::Result<bool> {
            let handle = self.handle.raw();
            let mut available = 0;
            check(unsafe { GetNumberOfConsoleInputEvents(handle, &mut available) })?;
            if available == 0 {
                return Ok(false);
            }
            let mut records = [INPUT_RECORD::default(); RECORDS_MAX];
            let mut count = 0;
            check(unsafe {
                ReadConsoleInputW(handle, records.as_mut_ptr(), available.min(RECORDS_MAX as u32), &mut count)
            })?;
            let mut mapped = [ConsoleRecord::Resize { cols: 1, rows: 1 }; RECORDS_MAX];
            let mut used = 0;
            for record in &records[..count as usize] {
                if let Some(record) = map_record(record) {
                    mapped[used] = record;
                    used += 1;
                }
            }
            let before = bytes.len() + resizes.len();
            decode_records(&mut self.decoder, &mapped[..used], bytes, resizes);
            Ok(bytes.len() + resizes.len() > before)
        }

        /// Waits for input, a wakeup, or `timeout`. Returns `(input_ready, wake_ready)`.
        pub(crate) fn wait(&self, waker: &ConsoleWaker, timeout: Option<Duration>) -> io::Result<(bool, bool)> {
            let handles = [waker.handle(), self.handle.raw()];
            // SAFETY: both handles are valid for the duration of the wait.
            let result = unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, millis(timeout)) };
            if result == WAIT_FAILED {
                return Err(io::Error::last_os_error());
            }
            // The wait consumes the auto-reset wake event; the console check does not consume.
            let wake_ready = result == WAIT_OBJECT_0;
            Ok((is_set(self.handle.raw()), wake_ready))
        }
    }

    /// The parts of an [`INPUT_RECORD`] the byte decoder uses.
    fn map_record(record: &INPUT_RECORD) -> Option<ConsoleRecord> {
        match u32::from(record.EventType) {
            KEY_EVENT => {
                // SAFETY: the event type says which union member is set.
                let key = unsafe { record.Event.KeyEvent };
                // SAFETY: `uChar` is the union's character member for a key event.
                let unit = unsafe { key.uChar.UnicodeChar };
                Some(ConsoleRecord::Key {
                    down: key.bKeyDown != 0,
                    vk: key.wVirtualKeyCode,
                    unit,
                    repeat: key.wRepeatCount,
                })
            }
            WINDOW_BUFFER_SIZE_EVENT => {
                // SAFETY: the event type says which union member is set.
                let size = unsafe { record.Event.WindowBufferSizeEvent.dwSize };
                Some(ConsoleRecord::Resize { cols: size.X.max(1) as u16, rows: size.Y.max(1) as u16 })
            }
            _ => None,
        }
    }

    /// A wakeup event for the reader thread, set from any thread. An auto-reset event coalesces
    /// wakeups and is consumed by [`ConsoleInput::wait`]'s `WaitForMultipleObjects` call.
    #[derive(Clone)]
    pub(crate) struct ConsoleWaker(Arc<OwnedHandle>);

    impl ConsoleWaker {
        pub(crate) fn new() -> io::Result<Self> {
            // SAFETY: an auto-reset event with no name and no security attributes.
            let event = unsafe { CreateEventW(null(), 0, 0, null()) };
            if event.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the handle is new and owned by nothing else.
            Ok(Self(Arc::new(unsafe { OwnedHandle::from_raw_handle(event) })))
        }

        fn handle(&self) -> HANDLE {
            self.0.as_raw_handle()
        }

        pub(crate) fn wake(&self) -> io::Result<()> {
            // SAFETY: the event handle is valid while `self` is alive.
            if unsafe { SetEvent(self.handle()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// `WaitForMultipleObjects` already consumed the auto-reset event; nothing is left.
        pub(crate) fn drain(&self) {}
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows_sys::Win32::System::Console::{COORD, KEY_EVENT_RECORD, WINDOW_BUFFER_SIZE_RECORD};

        fn key(down: bool, unit: u16, key_code: u16, repeat: u16) -> INPUT_RECORD {
            let mut record = INPUT_RECORD { EventType: KEY_EVENT as u16, ..Default::default() };
            let mut event = KEY_EVENT_RECORD {
                bKeyDown: down as i32,
                wRepeatCount: repeat,
                wVirtualKeyCode: key_code,
                ..Default::default()
            };
            event.uChar.UnicodeChar = unit;
            record.Event.KeyEvent = event;
            record
        }

        fn size(cols: i16, rows: i16) -> INPUT_RECORD {
            let mut record = INPUT_RECORD { EventType: WINDOW_BUFFER_SIZE_EVENT as u16, ..Default::default() };
            record.Event.WindowBufferSizeEvent = WINDOW_BUFFER_SIZE_RECORD { dwSize: COORD { X: cols, Y: rows } };
            record
        }

        #[test]
        fn records_decode_csi_u_with_its_base_layout_key() {
            // Cyrillic `Ctrl+с`: primary 1089, no shifted key, base layout 99 = 'c', Ctrl (5).
            let sequence = "\x1b[1089::99;5u";
            let records: Vec<INPUT_RECORD> = sequence.encode_utf16().map(|unit| key(true, unit, 0, 1)).collect();
            let mapped: Vec<ConsoleRecord> = records.iter().filter_map(map_record).collect();
            let mut decoder = ConsoleDecoder::default();
            let mut bytes = Vec::new();
            let mut resizes = Vec::new();
            decode_records(&mut decoder, &mapped, &mut bytes, &mut resizes);
            assert!(resizes.is_empty());
            assert_eq!(bytes, sequence.as_bytes());

            let mut live = crate::live_input::LiveDecoder::default();
            let mut events = Vec::new();
            live.feed_at(&bytes, false, std::time::Instant::now(), &mut events);
            live.flush_esc(&mut events);
            let key = events
                .into_iter()
                .find_map(|event| match event {
                    crate::tty::Event::Key(key) => Some(key),
                    _ => None,
                })
                .expect("CSI-u decoded to a key event");
            assert_eq!(key.code, crate::tty::KeyCode::Char('с'));
            assert_eq!(key.modifiers, crate::tty::Modifiers::CONTROL);
            assert_eq!(key.base_layout_key, Some('c'));
            assert!(crate::keys::is_ctrl_c(&key));
        }

        #[test]
        fn releases_textless_keys_repeats_and_resize_size() {
            let records =
                [key(false, 'a' as u16, 0x41, 1), key(true, 0, 0x10, 1), key(true, 'x' as u16, 0, 3), size(120, 40)];
            let mapped: Vec<ConsoleRecord> = records.iter().filter_map(map_record).collect();
            let mut decoder = ConsoleDecoder::default();
            let mut bytes = Vec::new();
            let mut resizes = Vec::new();
            decode_records(&mut decoder, &mapped, &mut bytes, &mut resizes);
            assert_eq!(bytes, b"xxx");
            assert_eq!(resizes.len(), 1);
            assert_eq!(resizes[0].0, 3);
            assert_eq!((resizes[0].1.cols, resizes[0].1.rows), (120, 40));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tty::{Event, KeyCode, Modifiers};

    fn records_for(text: &str) -> Vec<ConsoleRecord> {
        text.encode_utf16().map(|unit| ConsoleRecord::Key { down: true, vk: 0, unit, repeat: 1 }).collect()
    }

    fn decode_events(records: &[ConsoleRecord]) -> Vec<Event> {
        let mut decoder = ConsoleDecoder::default();
        let mut bytes = Vec::new();
        let mut resizes = Vec::new();
        decode_records(&mut decoder, records, &mut bytes, &mut resizes);
        assert!(resizes.is_empty());
        let mut live = crate::live_input::LiveDecoder::default();
        let mut events = Vec::new();
        live.feed_at(&bytes, false, std::time::Instant::now(), &mut events);
        live.flush_esc(&mut events);
        events
    }

    #[test]
    fn console_records_preserve_csi_u_base_layout_key() {
        // The Windows boundary must hand the shared decoder the terminal's own CSI-u sequence so
        // `Ctrl+с` from a Cyrillic layout still carries base layout 'c'.
        let events = decode_events(&records_for("\x1b[1089::99;5u"));
        let key = events
            .into_iter()
            .find_map(|event| match event {
                Event::Key(key) => Some(key),
                _ => None,
            })
            .expect("CSI-u decoded to a key event");
        assert_eq!(key.code, KeyCode::Char('с'));
        assert_eq!(key.modifiers, Modifiers::CONTROL);
        assert_eq!(key.base_layout_key, Some('c'));
        assert!(crate::keys::is_ctrl_c(&key));
    }

    #[test]
    fn console_records_skip_releases_and_textless_keys() {
        let records = [
            ConsoleRecord::Key { down: false, vk: 0x41, unit: 'a' as u16, repeat: 1 },
            ConsoleRecord::Key { down: false, vk: VK_MENU, unit: 0, repeat: 1 },
            ConsoleRecord::Key { down: true, vk: 0x10, unit: 0, repeat: 1 },
            ConsoleRecord::Key { down: true, vk: 0x58, unit: 'x' as u16, repeat: 3 },
        ];
        let mut decoder = ConsoleDecoder::default();
        let mut bytes = Vec::new();
        let mut resizes = Vec::new();
        decode_records(&mut decoder, &records, &mut bytes, &mut resizes);
        assert!(resizes.is_empty());
        assert_eq!(bytes, b"xxx");
    }

    #[test]
    fn console_records_preserve_alt_release_char() {
        let mut decoder = ConsoleDecoder::default();
        let mut bytes = Vec::new();
        let mut resizes = Vec::new();
        let records = [
            ConsoleRecord::Key { down: true, vk: VK_MENU, unit: 0, repeat: 1 },
            ConsoleRecord::Key { down: false, vk: 0x61, unit: 0, repeat: 1 },
            ConsoleRecord::Key { down: false, vk: VK_MENU, unit: 'é' as u16, repeat: 1 },
        ];
        decode_records(&mut decoder, &records, &mut bytes, &mut resizes);
        assert_eq!(bytes, "é".as_bytes());
    }

    #[test]
    fn console_records_keep_a_surrogate_pair_split_across_reads() {
        let pair: Vec<u16> = "😀".encode_utf16().collect();
        let (high, low) = (pair[0], pair[1]);
        let mut decoder = ConsoleDecoder::default();
        let mut bytes = Vec::new();
        let mut resizes = Vec::new();
        decode_records(
            &mut decoder,
            &[ConsoleRecord::Key { down: true, vk: 0x41, unit: 'a' as u16, repeat: 1 }],
            &mut bytes,
            &mut resizes,
        );
        assert_eq!(bytes, b"a");
        decode_records(
            &mut decoder,
            &[ConsoleRecord::Key { down: true, vk: 0, unit: high, repeat: 1 }],
            &mut bytes,
            &mut resizes,
        );
        assert_eq!(bytes, b"a");
        decode_records(
            &mut decoder,
            &[ConsoleRecord::Key { down: true, vk: 0, unit: low, repeat: 1 }],
            &mut bytes,
            &mut resizes,
        );
        assert_eq!(&bytes[1..], "😀".as_bytes());
    }

    #[test]
    fn console_records_keep_resize_between_inputs_in_order() {
        let records = [
            ConsoleRecord::Key { down: true, vk: 0x41, unit: 'a' as u16, repeat: 1 },
            ConsoleRecord::Resize { cols: 120, rows: 40 },
            ConsoleRecord::Key { down: true, vk: 0x42, unit: 'b' as u16, repeat: 1 },
        ];
        let mut decoder = ConsoleDecoder::default();
        let mut bytes = Vec::new();
        let mut resizes = Vec::new();
        decode_records(&mut decoder, &records, &mut bytes, &mut resizes);
        assert_eq!(bytes, b"ab");
        assert_eq!(resizes.len(), 1);
        assert_eq!(resizes[0].0, 1, "resize sits between the two key bytes");
        assert_eq!((resizes[0].1.cols, resizes[0].1.rows), (120, 40));
    }
}
