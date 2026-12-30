//! The events the terminal sends: termina's, with what mare needs besides.

use super::{KeyCode, KeyEventKind, KeyEventState, Modifiers, MouseEvent, WindowSize};

/// Terminal key event with optional Kitty `base_layout_key` (`CSI code:shifted:base;mods u`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    pub code: KeyCode,
    pub modifiers: Modifiers,
    pub kind: KeyEventKind,
    pub state: KeyEventState,
    pub base_layout_key: Option<char>,
}

impl KeyEvent {
    /// Construct a press key event with no extra state or alternate layout key.
    pub const fn new(code: KeyCode, modifiers: Modifiers) -> Self {
        Self { code, modifiers, kind: KeyEventKind::Press, state: KeyEventState::NONE, base_layout_key: None }
    }

    /// Attach a Kitty base layout key to this event.
    pub const fn with_base_layout_key(mut self, base_layout_key: Option<char>) -> Self {
        self.base_layout_key = base_layout_key;
        self
    }
}

impl From<termina::event::KeyEvent> for KeyEvent {
    fn from(ev: termina::event::KeyEvent) -> Self {
        Self { code: ev.code, modifiers: ev.modifiers, kind: ev.kind, state: ev.state, base_layout_key: None }
    }
}

/// Terminal event wrapping `termina::Event` so `Event::Key` carries [`KeyEvent`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Key(KeyEvent),
    Mouse(MouseEvent),
    WindowResized(WindowSize),
    Paste(String),
    FocusIn,
    FocusOut,
    /// A terminal reply as received, where [`termina::Event`] would lose what it says (DA1, DCS).
    Reply(Vec<u8>),
    Termina(termina::Event),
}

/// A terminal event stamped with its arrival timestamp when read by `mare-input`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimedEvent {
    pub event: Event,
    pub at: std::time::Instant,
}

impl Event {
    /// Whether this event carries a raw terminal escape reply (DA1/DECRPM/OSC).
    pub fn is_escape(&self) -> bool {
        matches!(self, Self::Reply(_)) || matches!(self, Self::Termina(e) if e.is_escape())
    }

    /// 1-based terminal row when this event is a Cursor Position Report (`CSI row;col R`).
    pub fn cursor_position_row(&self) -> Option<usize> {
        match self {
            Self::Termina(termina::Event::Csi(termina::escape::csi::Csi::Cursor(
                termina::escape::csi::Cursor::ActivePositionReport { line, .. },
            ))) => Some(line.get() as usize),
            _ => None,
        }
    }

    /// Construct a 1-based Cursor Position Report event (`CSI line;col R`).
    pub fn cursor_position_report(line: u16, col: u16) -> Self {
        Self::Termina(termina::Event::Csi(termina::escape::csi::Csi::Cursor(
            termina::escape::csi::Cursor::ActivePositionReport {
                line: termina::OneBased::new(line.max(1)).expect("non-zero"),
                col: termina::OneBased::new(col.max(1)).expect("non-zero"),
            },
        )))
    }
}

impl From<termina::Event> for Event {
    fn from(ev: termina::Event) -> Self {
        match ev {
            termina::Event::Key(k) => Self::Key(KeyEvent::from(k)),
            termina::Event::Mouse(m) => Self::Mouse(m),
            termina::Event::WindowResized(w) => Self::WindowResized(w),
            termina::Event::Paste(p) => Self::Paste(p),
            termina::Event::FocusIn => Self::FocusIn,
            termina::Event::FocusOut => Self::FocusOut,
            other => Self::Termina(other),
        }
    }
}
