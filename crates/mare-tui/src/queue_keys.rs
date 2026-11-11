//! Which key does what while messages wait in the agent's queue (SPEC §6.8, "排队的消息"):
//! with an empty input ↑ selects a queued message, ↑/↓ move between them, Enter loads the
//! selected one into the input to edit it in place, Delete removes it and Esc leaves; while one
//! is being edited Esc puts it back unchanged (it never interrupts the turn: like a completion
//! menu, a queue edit consumes Esc first, SPEC §6.8.1) and Enter on an emptied input removes it.
//! The state lives in the `ui` plugin (`plugins/lua/ui/queue_edit.lua`); this only decides which
//! key becomes which `input/queue-*` event, so the keys cannot reach the history or the editor.

use crate::tty::{KeyCode, KeyEvent};

/// `mare.ui.set_queue_mode`: nothing selected, a message selected, a message being edited.
pub const OFF: u8 = 0;
pub const SELECTING: u8 = 1;
pub const EDITING: u8 = 2;

/// What the key does.
#[derive(Debug, PartialEq)]
pub enum Route {
    /// Not a queue key: the normal key handling goes on.
    Pass,
    /// Send this event to the `ui` plugin and swallow the key; the mode the app should assume
    /// until the plugin answers.
    Emit { event: &'static str, delta: Option<i32>, mode: u8 },
    /// A selection is open and some other key came: leave it, then handle the key normally.
    LeaveThenPass,
}

fn emit(event: &'static str, mode: u8) -> Route {
    Route::Emit { event, delta: None, mode }
}

/// `queued`: messages waiting; `editor_empty`: nothing typed; `browsing_history`: ↑ is walking
/// the input history; `completion_open`: a completion menu owns Esc, ↑ and Enter.
pub fn route(
    mode: u8,
    queued: usize,
    editor_empty: bool,
    browsing_history: bool,
    completion_open: bool,
    key: &KeyEvent,
) -> Route {
    if queued == 0 || completion_open {
        return Route::Pass;
    }
    if !key.modifiers.is_empty() {
        return if mode == SELECTING { Route::LeaveThenPass } else { Route::Pass };
    }
    match (mode, &key.code) {
        (SELECTING, KeyCode::Up) => Route::Emit { event: "input/queue-move", delta: Some(-1), mode },
        (SELECTING, KeyCode::Down) => Route::Emit { event: "input/queue-move", delta: Some(1), mode },
        (SELECTING, KeyCode::Enter) => emit("input/queue-edit", EDITING),
        (SELECTING, KeyCode::Delete | KeyCode::Backspace) => emit("input/queue-remove", SELECTING),
        (SELECTING, KeyCode::Escape) => emit("input/queue-cancel", OFF),
        (SELECTING, _) => Route::LeaveThenPass,
        (EDITING, KeyCode::Escape) => emit("input/queue-cancel", OFF),
        (EDITING, KeyCode::Enter) if editor_empty => emit("input/queue-remove", OFF),
        (EDITING, _) => Route::Pass,
        (_, KeyCode::Up) if editor_empty && !browsing_history => emit("input/queue-select", SELECTING),
        (_, KeyCode::Enter) if editor_empty && !browsing_history => emit("input/queue-menu", OFF),
        _ => Route::Pass,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tty::Modifiers;

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, Modifiers::NONE)
    }

    fn r(mode: u8, empty: bool, code: KeyCode) -> Route {
        route(mode, 2, empty, false, false, &k(code))
    }

    #[test]
    fn up_on_an_empty_input_selects_and_enter_opens_the_menu() {
        assert_eq!(r(OFF, true, KeyCode::Up), emit("input/queue-select", SELECTING));
        assert_eq!(r(OFF, true, KeyCode::Enter), emit("input/queue-menu", OFF));
        assert_eq!(r(OFF, false, KeyCode::Up), Route::Pass);
        assert_eq!(route(OFF, 0, true, false, false, &k(KeyCode::Up)), Route::Pass);
        assert_eq!(route(OFF, 2, true, true, false, &k(KeyCode::Up)), Route::Pass);
    }

    #[test]
    fn a_selection_takes_the_arrows_enter_delete_and_esc() {
        assert_eq!(
            r(SELECTING, true, KeyCode::Up),
            Route::Emit { event: "input/queue-move", delta: Some(-1), mode: SELECTING }
        );
        assert_eq!(
            r(SELECTING, true, KeyCode::Down),
            Route::Emit { event: "input/queue-move", delta: Some(1), mode: SELECTING }
        );
        assert_eq!(r(SELECTING, true, KeyCode::Enter), emit("input/queue-edit", EDITING));
        assert_eq!(r(SELECTING, true, KeyCode::Delete), emit("input/queue-remove", SELECTING));
        assert_eq!(r(SELECTING, true, KeyCode::Escape), emit("input/queue-cancel", OFF));
        assert_eq!(r(SELECTING, true, KeyCode::Char('x')), Route::LeaveThenPass);
    }

    #[test]
    fn editing_only_takes_esc_and_enter_on_an_emptied_input() {
        assert_eq!(r(EDITING, false, KeyCode::Escape), emit("input/queue-cancel", OFF));
        assert_eq!(r(EDITING, false, KeyCode::Enter), Route::Pass);
        assert_eq!(r(EDITING, true, KeyCode::Enter), emit("input/queue-remove", OFF));
        assert_eq!(r(EDITING, false, KeyCode::Up), Route::Pass);
    }

    #[test]
    fn a_completion_menu_keeps_its_keys_and_a_chord_leaves_the_selection() {
        assert_eq!(route(EDITING, 2, false, false, true, &k(KeyCode::Escape)), Route::Pass);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL);
        assert_eq!(route(SELECTING, 2, true, false, false, &ctrl_c), Route::LeaveThenPass);
        assert_eq!(route(OFF, 2, true, false, false, &ctrl_c), Route::Pass);
    }
}
