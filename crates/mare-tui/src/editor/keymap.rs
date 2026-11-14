//! Key handling: one match from key to edit, motion or action.

use super::*;

impl Editor {
    pub fn handle_key(&mut self, ev: KeyEvent) -> EditorAction {
        if ev.kind == KeyEventKind::Release {
            return EditorAction::None;
        }
        let m = ev.modifiers;
        let ctrl = m.contains(Modifiers::CONTROL);
        let alt = m.contains(Modifiers::ALT);
        let shift = m.contains(Modifiers::SHIFT);
        let plain = !ctrl && !alt;

        let vertical = matches!(ev.code, KeyCode::Up | KeyCode::Down);
        if !vertical {
            self.preferred_x = None;
        }

        let action = match ev.code {
            KeyCode::Enter if shift || alt => {
                self.insert_newline();
                EditorAction::Changed
            }
            KeyCode::Char('j') if ctrl && !alt => {
                self.insert_newline();
                EditorAction::Changed
            }
            KeyCode::Enter if !ctrl => {
                if self.col > 0 && self.lines[self.row][..self.col].ends_with('\\') {
                    self.begin(LastOp::Other);
                    self.delete_range(self.row, self.col - 1..self.col);
                    self.insert_str("\n");
                    EditorAction::Changed
                } else {
                    let (text, elements) = self.text_with_elements();
                    self.last_submitted_elements = elements;
                    self.snapshot();
                    self.clear();
                    EditorAction::Submit(text)
                }
            }
            KeyCode::Left if ctrl || alt => {
                self.move_word_left();
                EditorAction::None
            }
            KeyCode::Right if ctrl || alt => {
                self.move_word_right();
                EditorAction::None
            }
            KeyCode::Char('b') if alt && !ctrl => {
                self.move_word_left();
                EditorAction::None
            }
            KeyCode::Char('f') if alt && !ctrl => {
                self.move_word_right();
                EditorAction::None
            }
            KeyCode::Left if plain => {
                self.move_left();
                EditorAction::None
            }
            KeyCode::Right if plain => {
                self.move_right();
                EditorAction::None
            }
            KeyCode::Char('b') if ctrl && !alt => {
                self.move_left();
                EditorAction::None
            }
            KeyCode::Char('f') if ctrl && !alt => {
                self.move_right();
                EditorAction::None
            }
            KeyCode::Home => {
                self.col = 0;
                EditorAction::None
            }
            KeyCode::Char('a') if ctrl && !alt => {
                self.col = 0;
                EditorAction::None
            }
            KeyCode::End => {
                self.col = self.lines[self.row].len();
                EditorAction::None
            }
            KeyCode::Char('e') if ctrl && !alt => {
                self.col = self.lines[self.row].len();
                EditorAction::None
            }
            KeyCode::Up if !ctrl && !alt => self.move_vertical(-1),
            KeyCode::Down if !ctrl && !alt => self.move_vertical(1),
            KeyCode::Char('p') if ctrl && !alt => self.move_vertical(-1),
            KeyCode::Char('n') if ctrl && !alt => self.move_vertical(1),
            KeyCode::Backspace if alt || ctrl => self.delete_word_back(),
            KeyCode::Char('w') if ctrl && !alt => self.delete_word_back(),
            KeyCode::Char('h') if ctrl && !alt => {
                self.begin(LastOp::Delete);
                if self.backspace() { EditorAction::Changed } else { EditorAction::None }
            }
            KeyCode::Backspace if self.shell > 0 && self.buffer_empty() => {
                self.snapshot();
                self.shell -= 1;
                EditorAction::Changed
            }
            KeyCode::Backspace => {
                self.begin(LastOp::Delete);
                if self.backspace() { EditorAction::Changed } else { EditorAction::None }
            }
            KeyCode::Delete if alt || ctrl => self.delete_word_forward(),
            KeyCode::Char('d') if alt && !ctrl => self.delete_word_forward(),
            KeyCode::Delete => {
                self.begin(LastOp::Delete);
                if self.delete_forward() { EditorAction::Changed } else { EditorAction::None }
            }
            KeyCode::Char('d') if ctrl && !alt => {
                if self.is_empty() {
                    EditorAction::Unhandled
                } else {
                    self.begin(LastOp::Delete);
                    if self.delete_forward() { EditorAction::Changed } else { EditorAction::None }
                }
            }
            KeyCode::Char('u') if ctrl && !alt => {
                if self.col == 0 {
                    EditorAction::None
                } else {
                    self.kill_range(0..self.col, true);
                    EditorAction::Changed
                }
            }
            KeyCode::Char('k') if ctrl && !alt => {
                let len = self.lines[self.row].len();
                if self.col < len {
                    self.kill_range(self.col..len, false);
                    EditorAction::Changed
                } else if self.row + 1 < self.lines.len() {
                    let accumulate = self.last_op == LastOp::Kill;
                    self.begin(LastOp::Other);
                    self.delete_forward();
                    self.push_kill("\n".into(), false, accumulate);
                    self.last_op = LastOp::Kill;
                    EditorAction::Changed
                } else {
                    EditorAction::None
                }
            }
            KeyCode::Char('y') if ctrl && !alt => self.yank(),
            KeyCode::Char('y') if alt && !ctrl => self.yank_pop(),
            KeyCode::Char('z') if ctrl && !alt => {
                if self.undo() {
                    EditorAction::Changed
                } else {
                    EditorAction::None
                }
            }
            KeyCode::Char('_') if ctrl => {
                if self.undo() {
                    EditorAction::Changed
                } else {
                    EditorAction::None
                }
            }
            KeyCode::Char('!') if plain && self.shell_enabled && self.shell < 2 && self.buffer_empty() => {
                self.snapshot();
                self.last_op = LastOp::Other;
                self.shell += 1;
                EditorAction::Changed
            }
            KeyCode::Char(c) if plain => {
                // fish/pi-style undo units: whitespace starts a new unit, so one undo removes the
                // last word together with the space before it (pi `insertCharacter`)
                if c.is_whitespace() || self.last_op != LastOp::Insert {
                    self.snapshot();
                }
                self.last_op = LastOp::Insert;
                let mut buf = [0u8; 4];
                self.insert_str(c.encode_utf8(&mut buf));
                EditorAction::Changed
            }
            _ => EditorAction::Unhandled,
        };
        if !matches!(action, EditorAction::Changed) && action != EditorAction::Unhandled {
            // movement breaks undo coalescing
            if !matches!(ev.code, KeyCode::Char(_)) || ctrl || alt {
                self.last_op = LastOp::Other;
            }
        }
        action
    }
}
