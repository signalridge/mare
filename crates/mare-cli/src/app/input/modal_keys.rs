//! Key routing inside an open modal.

use crate::app::view::modal::HelpAct;
use crate::app::*;

enum SelectOutcome {
    Continue,
    Close,
    OpenHelp,
    ReturnEarly,
}

struct SelectNavCtx<'a> {
    items: &'a mut Vec<SelectItem>,
    filter: &'a mut String,
    selected: &'a mut usize,
    tabs: &'a mut Vec<SelectTab>,
    tab: &'a mut usize,
    searching: &'a mut bool,
    vim: bool,
    count: &'a mut usize,
    body_scroll: &'a mut usize,
    body_max: usize,
    preview_scroll: &'a mut usize,
    preview_max: usize,
    visible: &'a [usize],
    step: usize,
}

fn scroll_pane(scroll: &mut usize, max: usize, delta: isize) {
    if delta < 0 {
        *scroll = scroll.saturating_sub(delta.unsigned_abs());
    } else {
        *scroll = scroll.saturating_add(delta as usize).min(max);
    }
}

fn apply_scroll_key(code: KeyCode, scroll: &mut usize, max: usize, page: isize, vim: bool) -> bool {
    match code {
        KeyCode::Up => scroll_pane(scroll, max, -1),
        KeyCode::Down => scroll_pane(scroll, max, 1),
        KeyCode::Char(c @ ('k' | 'j')) if vim => scroll_pane(scroll, max, if c == 'k' { -1 } else { 1 }),
        KeyCode::PageUp => scroll_pane(scroll, max, -page),
        KeyCode::PageDown => scroll_pane(scroll, max, page),
        KeyCode::Home => *scroll = 0,
        KeyCode::End => *scroll = max,
        _ => return false,
    }
    true
}

impl App {
    pub(super) fn handle_modal_key(&mut self, key: KeyEvent) {
        self.handle_modal_key_inner(key);
        self.notify_highlight();
    }

    fn handle_modal_key_inner(&mut self, key: KeyEvent) {
        let info_max = self.info_scroll_max;
        let body_max = self.modal_body_scroll_max;
        let preview_max = self.modal_preview_scroll_max;
        let Some(modal) = self.modal.as_mut() else { return };
        let mut close = false;
        let mut open_help = false;
        let mut help_choice: Option<Option<usize>> = None;
        match modal {
            Modal::Select { selected, body_scroll, reply, kind, .. } if kind == "confirm" => {
                close = handle_confirm_modal_key(key, selected, body_scroll, body_max, reply);
            }
            Modal::Select {
                items,
                filter,
                selected,
                reply,
                tabs,
                tab,
                searching,
                keys,
                vim,
                count,
                body_scroll,
                preview_scroll,
                ..
            } => {
                match handle_select_modal_key(
                    key,
                    items,
                    filter,
                    selected,
                    reply,
                    tabs,
                    tab,
                    searching,
                    keys,
                    *vim,
                    count,
                    body_scroll,
                    body_max,
                    preview_scroll,
                    preview_max,
                ) {
                    SelectOutcome::Continue => {}
                    SelectOutcome::Close => close = true,
                    SelectOutcome::OpenHelp => open_help = true,
                    SelectOutcome::ReturnEarly => return,
                }
            }
            Modal::Help { items, filter, selected, .. } => {
                help_choice = handle_help_modal_key(key, items, filter, selected);
            }
            Modal::Input { editor, reply, .. } => {
                close = handle_input_modal_key(key, editor, reply);
            }
            Modal::Info { scroll, .. } => {
                close = handle_info_modal_key(key, scroll, info_max);
            }
        }
        if open_help {
            self.open_modal_help();
            return;
        }
        if let Some(choice) = help_choice {
            self.dispatch_help_choice(choice);
            return;
        }
        if close {
            self.modal = self.modal_stack.pop();
        }
    }

    fn dispatch_help_choice(&mut self, choice: Option<usize>) {
        let Some(Modal::Help { acts, .. }) = self.modal.take() else { return };
        self.modal = self.modal_stack.pop();
        let mut acts = acts;
        if let Some(i) = choice
            && i < acts.len()
        {
            match acts.swap_remove(i) {
                HelpAct::Key(k) if self.modal.is_some() => self.handle_modal_key(k),
                HelpAct::Key(k) => self.handle_key(k),
                HelpAct::Action(a) => {
                    self.run_action(&a);
                }
            }
        }
    }
}

fn handle_confirm_modal_key(
    key: KeyEvent,
    selected: &mut usize,
    body_scroll: &mut usize,
    body_max: usize,
    reply: &mut Option<oneshot::Sender<Option<SelectReply>>>,
) -> bool {
    let answer = |r: &mut Option<oneshot::Sender<Option<SelectReply>>>, i: Option<usize>| {
        if let Some(r) = r.take() {
            let _ = r.send(i.map(|index| SelectReply { index, tab: 0, key: None, filter: String::new() }));
        }
    };
    match key.code {
        KeyCode::Char(c @ ('y' | 'Y' | 'n' | 'N')) => {
            answer(reply, Some(usize::from(matches!(c, 'n' | 'N'))));
            true
        }
        KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('h' | 'l') => {
            *selected = 1 - (*selected).min(1);
            false
        }
        code if apply_scroll_key(code, body_scroll, body_max, 5, true) => false,
        KeyCode::Enter => {
            answer(reply, Some(*selected));
            true
        }
        KeyCode::Escape | KeyCode::Char('q') => {
            answer(reply, None);
            true
        }
        KeyCode::Char('c') if key.modifiers.contains(Modifiers::CONTROL) => {
            answer(reply, None);
            true
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_select_modal_key(
    key: KeyEvent,
    items: &mut Vec<SelectItem>,
    filter: &mut String,
    selected: &mut usize,
    reply: &mut Option<oneshot::Sender<Option<SelectReply>>>,
    tabs: &mut Vec<SelectTab>,
    tab: &mut usize,
    searching: &mut bool,
    keys: &[(char, String)],
    vim: bool,
    count: &mut usize,
    body_scroll: &mut usize,
    body_max: usize,
    preview_scroll: &mut usize,
    preview_max: usize,
) -> SelectOutcome {
    let visible = filter_items(items, filter);
    // Ctrl+<letter> action keys are kept as control characters (`keys = {"ctrl+d"}`):
    // they work while typing a search too, so letters can always search
    let ctrl_char = match key.code {
        KeyCode::Char(c) if key.modifiers.contains(Modifiers::CONTROL) && c.is_ascii_alphabetic() => {
            Some(((c.to_ascii_lowercase() as u8) & 0x1f) as char)
        }
        _ => None,
    };
    // a count prefix (vim): digits while not searching
    let step = (*count).max(1);
    if !matches!(key.code, KeyCode::Char('0'..='9')) || *searching || !vim {
        *count = 0;
    }
    let selected_is_selectable = visible.get(*selected).is_some_and(|&i| items[i].is_selectable());
    let mut outcome = SelectOutcome::Continue;

    match key.code {
        KeyCode::Escape if *searching && !filter.is_empty() => {
            filter.clear();
            *searching = false;
            *selected = 0;
        }
        KeyCode::Escape => {
            cancel_select_reply(reply);
            outcome = SelectOutcome::Close;
        }
        KeyCode::Enter => {
            // An unselectable row stays visible but cannot complete the picker.
            if !selected_is_selectable {
                return SelectOutcome::ReturnEarly;
            }
            send_select_reply(reply, items, &visible, *selected, *tab, filter, None);
            outcome = SelectOutcome::Close;
        }
        KeyCode::Char(_) if ctrl_char.is_some_and(|cc| keys.iter().any(|(k, _)| *k == cc)) => {
            if selected_is_selectable {
                send_select_reply(reply, items, &visible, *selected, *tab, filter, ctrl_char);
                outcome = SelectOutcome::Close;
            }
        }
        // `keys = {"tab"}`: Tab is an action on the item (the model picker's
        // parameters, SPEC §6.8), also while typing a filter
        KeyCode::Tab if keys.iter().any(|(k, _)| *k == '\t') => {
            if selected_is_selectable {
                send_select_reply(reply, items, &visible, *selected, *tab, filter, Some('\t'));
                outcome = SelectOutcome::Close;
            }
        }
        // an extra action key on the highlighted item (not while typing a filter)
        KeyCode::Char(c)
            if !*searching && !key.modifiers.contains(Modifiers::CONTROL) && keys.iter().any(|(k, _)| *k == c) =>
        {
            if selected_is_selectable {
                send_select_reply(reply, items, &visible, *selected, *tab, filter, Some(c));
                outcome = SelectOutcome::Close;
            }
        }
        KeyCode::Char('c') if key.modifiers.contains(Modifiers::CONTROL) => {
            cancel_select_reply(reply);
            outcome = SelectOutcome::Close;
        }
        KeyCode::Char('?') if !*searching && filter.is_empty() => {
            outcome = SelectOutcome::OpenHelp;
        }
        _ => {
            let prev_selected = *selected;
            let prev_tab = *tab;
            let mut ctx = SelectNavCtx {
                items,
                filter,
                selected,
                tabs,
                tab,
                searching,
                vim,
                count,
                body_scroll,
                body_max,
                preview_scroll,
                preview_max,
                visible: &visible,
                step,
            };
            if !handle_select_nav_key(&key, &mut ctx) {
                handle_select_filter_key(&key, ctx.filter, ctx.searching, ctx.selected);
            }
            if *selected != prev_selected || *tab != prev_tab {
                *preview_scroll = 0;
            }
        }
    }

    // after a filter / tab change the first row may be unselectable
    if !matches!(outcome, SelectOutcome::Close) {
        let vis = filter_items(items, filter);
        *selected = skip_unselectable(items, &vis, (*selected).min(vis.len().saturating_sub(1)), true);
    }
    outcome
}

fn handle_select_nav_key(key: &KeyEvent, ctx: &mut SelectNavCtx<'_>) -> bool {
    let n_tabs = ctx.tabs.len();
    let n = ctx.visible.len();
    let mv = |selected: &mut usize, to: usize, down: bool| {
        *selected = skip_unselectable(ctx.items, ctx.visible, to, down);
    };
    if key.modifiers.contains(Modifiers::SHIFT) {
        let (scroll, max) = if ctx.preview_max > 0 {
            (&mut *ctx.preview_scroll, ctx.preview_max)
        } else {
            (&mut *ctx.body_scroll, ctx.body_max)
        };
        if apply_scroll_key(key.code, scroll, max, 5, false) {
            return true;
        }
    }
    if key.modifiers.contains(Modifiers::CONTROL) {
        let (scroll, max) = if ctx.body_max > 0 {
            (&mut *ctx.body_scroll, ctx.body_max)
        } else {
            (&mut *ctx.preview_scroll, ctx.preview_max)
        };
        if apply_scroll_key(key.code, scroll, max, 5, false) {
            return true;
        }
    }
    match key.code {
        KeyCode::Char(d @ '0'..='9') if ctx.vim && !*ctx.searching && (d != '0' || *ctx.count > 0) => {
            *ctx.count = (*ctx.count * 10 + d.to_digit(10).unwrap_or(0) as usize).min(9999);
        }
        KeyCode::Char('j') if ctx.vim && !*ctx.searching => {
            mv(ctx.selected, (*ctx.selected + ctx.step).min(n.saturating_sub(1)), true);
        }
        KeyCode::Char('k') if ctx.vim && !*ctx.searching => {
            mv(ctx.selected, ctx.selected.saturating_sub(ctx.step), false);
        }
        KeyCode::Char('g') if ctx.vim && !*ctx.searching => mv(ctx.selected, 0, true),
        KeyCode::Char('G') if ctx.vim && !*ctx.searching => mv(ctx.selected, n.saturating_sub(1), false),
        KeyCode::Char('l') if ctx.vim && !*ctx.searching && n_tabs > 1 => {
            switch_select_tab(ctx.items, ctx.selected, ctx.filter, ctx.tabs, ctx.tab, *ctx.tab + 1);
        }
        KeyCode::Char('h') if ctx.vim && !*ctx.searching && n_tabs > 1 => {
            switch_select_tab(ctx.items, ctx.selected, ctx.filter, ctx.tabs, ctx.tab, *ctx.tab + n_tabs - 1);
        }
        // ↑ / ↓ wrap around, past any headings
        KeyCode::Up => {
            let ok = |p: usize| ctx.visible.get(p).is_some_and(|&i| ctx.items[i].is_selectable());
            let to = (0..*ctx.selected).rev().find(|&p| ok(p)).or_else(|| (0..n).rev().find(|&p| ok(p)));
            *ctx.selected = to.unwrap_or(*ctx.selected);
        }
        KeyCode::Down => {
            let ok = |p: usize| ctx.visible.get(p).is_some_and(|&i| ctx.items[i].is_selectable());
            let to = (*ctx.selected + 1..n).find(|&p| ok(p)).or_else(|| (0..n).find(|&p| ok(p)));
            *ctx.selected = to.unwrap_or(*ctx.selected);
        }
        KeyCode::PageUp => mv(ctx.selected, ctx.selected.saturating_sub(10), false),
        KeyCode::PageDown => mv(ctx.selected, (*ctx.selected + 10).min(n.saturating_sub(1)), true),
        KeyCode::Home => mv(ctx.selected, 0, true),
        KeyCode::End => mv(ctx.selected, n.saturating_sub(1), false),
        KeyCode::Tab | KeyCode::Right if n_tabs > 1 => {
            switch_select_tab(ctx.items, ctx.selected, ctx.filter, ctx.tabs, ctx.tab, *ctx.tab + 1);
        }
        KeyCode::BackTab | KeyCode::Left if n_tabs > 1 => {
            switch_select_tab(ctx.items, ctx.selected, ctx.filter, ctx.tabs, ctx.tab, *ctx.tab + n_tabs - 1);
        }
        KeyCode::Char(']') if n_tabs > 1 && !*ctx.searching => {
            switch_select_tab(ctx.items, ctx.selected, ctx.filter, ctx.tabs, ctx.tab, *ctx.tab + 1);
        }
        KeyCode::Char('[') if n_tabs > 1 && !*ctx.searching => {
            switch_select_tab(ctx.items, ctx.selected, ctx.filter, ctx.tabs, ctx.tab, *ctx.tab + n_tabs - 1);
        }
        _ => return false,
    }
    true
}

fn handle_select_filter_key(key: &KeyEvent, filter: &mut String, searching: &mut bool, selected: &mut usize) {
    match key.code {
        KeyCode::Char('/') if !*searching => *searching = true,
        KeyCode::Backspace => {
            filter.pop();
            *selected = 0;
            if filter.is_empty() {
                *searching = false;
            }
        }
        // typing filters right away (the search border shows it); with vim keys a
        // leading j/k/h/l/g/G/digit moves instead (`/` searches for those)
        KeyCode::Char(c) if !key.modifiers.contains(Modifiers::CONTROL) => {
            filter.push(c);
            *searching = true;
            *selected = 0;
        }
        _ => {}
    }
}

fn switch_select_tab(
    items: &mut Vec<SelectItem>,
    selected: &mut usize,
    filter: &mut String,
    tabs: &mut [SelectTab],
    tab: &mut usize,
    next: usize,
) {
    if tabs.len() < 2 {
        return;
    }
    tabs[*tab].items = std::mem::take(items);
    tabs[*tab].selected = *selected;
    *tab = next % tabs.len();
    *items = std::mem::take(&mut tabs[*tab].items);
    *selected = tabs[*tab].selected;
    filter.clear();
}

fn cancel_select_reply(reply: &mut Option<oneshot::Sender<Option<SelectReply>>>) {
    if let Some(r) = reply.take() {
        let _ = r.send(None);
    }
}

fn send_select_reply(
    reply: &mut Option<oneshot::Sender<Option<SelectReply>>>,
    items: &[SelectItem],
    visible: &[usize],
    selected: usize,
    tab: usize,
    filter: &str,
    key: Option<char>,
) {
    if let Some(r) = reply.take() {
        let pick = visible.get(selected).filter(|&&i| items[i].is_selectable()).map(|&index| SelectReply {
            index,
            tab,
            key,
            filter: filter.to_string(),
        });
        let _ = r.send(pick);
    }
}

fn handle_help_modal_key(
    key: KeyEvent,
    items: &[SelectItem],
    filter: &mut String,
    selected: &mut usize,
) -> Option<Option<usize>> {
    let visible = filter_items(items, filter);
    match key.code {
        KeyCode::Escape => return Some(None),
        // Ctrl+C closes the topmost overlay like Esc (SPEC §6.8.1 row 6)
        KeyCode::Char('c') if key.modifiers.contains(Modifiers::CONTROL) => return Some(None),
        KeyCode::Enter => return Some(visible.get(*selected).copied()),
        KeyCode::Up => *selected = selected.checked_sub(1).unwrap_or(visible.len().saturating_sub(1)),
        KeyCode::Down => *selected = (*selected + 1) % visible.len().max(1),
        KeyCode::Backspace => {
            filter.pop();
            *selected = 0;
        }
        KeyCode::Char(c) if !key.modifiers.contains(Modifiers::CONTROL) => {
            filter.push(c);
            *selected = 0;
        }
        _ => {}
    }
    None
}

fn handle_input_modal_key(
    key: KeyEvent,
    editor: &mut Editor,
    reply: &mut Option<oneshot::Sender<Option<String>>>,
) -> bool {
    match key.code {
        KeyCode::Char('c') if key.modifiers.contains(Modifiers::CONTROL) => {
            if let Some(r) = reply.take() {
                let _ = r.send(None);
            }
            true
        }
        KeyCode::Escape => {
            if let Some(r) = reply.take() {
                let _ = r.send(None);
            }
            true
        }
        _ => {
            if let EditorAction::Submit(t) = editor.handle_key(key) {
                if let Some(r) = reply.take() {
                    let _ = r.send(Some(t));
                }
                true
            } else {
                false
            }
        }
    }
}

fn handle_info_modal_key(key: KeyEvent, scroll: &mut usize, info_max: usize) -> bool {
    if apply_scroll_key(key.code, scroll, info_max, 10, true) {
        return false;
    }
    match key.code {
        KeyCode::Char(' ') => *scroll = (*scroll + 10).min(info_max),
        // Ctrl+D does nothing over an overlay (SPEC §6.8.1 row 6)
        KeyCode::Char('d') if key.modifiers.contains(Modifiers::CONTROL) => {}
        _ => return true,
    }
    false
}
