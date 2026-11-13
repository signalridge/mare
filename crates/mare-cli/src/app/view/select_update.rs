//! An open select's items replaced in place (`UiCmd::SelectUpdate`, the `:update()` of the handle
//! `mare.ui.select{on_open=…}` gives): a list that changes under the user (the session picker's
//! index catching up) keeps the search text, the searching state and the highlighted item —
//! found again by its `id`, else by its label — instead of being closed and opened again.

use mare_shared::ui::{SelectItem, SelectTab};

/// What identifies an item across updates: its `id`, else its label.
fn key(it: &SelectItem) -> &str {
    it.id.as_deref().unwrap_or(&it.label)
}

/// Take over the lazily loaded preview of the same item when the new one comes without one.
fn keep_previews(old: &mut [SelectItem], new: &mut [SelectItem]) {
    for n in new.iter_mut().filter(|n| n.preview.is_none()) {
        if let Some(o) = old.iter_mut().find(|o| key(o) == key(n)) {
            n.preview = o.preview.take();
        }
    }
}

/// The position in `new` (all items, no filter) of the item at `old[at]`, if it is still there.
fn same_item(old: &[SelectItem], at: Option<usize>, new: &[SelectItem]) -> Option<usize> {
    let k = key(old.get(at?)?);
    new.iter().position(|n| n.is_selectable() && key(n) == k)
}

/// Replace the active list (and, when `new_tabs` is given, every tab) of an open select.
/// `selected` is a position in what the filter shows, and stays on the same item when the item
/// is still shown, else on the nearest selectable item.
pub(crate) fn apply(
    items: &mut Vec<SelectItem>,
    selected: &mut usize,
    tabs: &mut Vec<SelectTab>,
    tab: usize,
    filter: &str,
    mut new_items: Vec<SelectItem>,
    new_tabs: Vec<SelectTab>,
) {
    use crate::app::{filter_items as visible, skip_unselectable as first_item};
    let shown = visible(items, filter);
    let current = shown.get(*selected).copied();
    if !new_tabs.is_empty() {
        let mut new_tabs = new_tabs;
        for (i, nt) in new_tabs.iter_mut().enumerate() {
            if i == tab {
                continue;
            }
            // an inactive tab: its selection is a position in its (unfiltered) items
            if let Some(old) = tabs.get_mut(i) {
                if let Some(p) = same_item(&old.items, Some(old.selected), &nt.items) {
                    nt.selected = p;
                }
                keep_previews(&mut old.items, &mut nt.items);
            }
        }
        if let Some(active) = new_tabs.get_mut(tab) {
            new_items = std::mem::take(&mut active.items);
        }
        *tabs = new_tabs;
    }
    let at = same_item(items, current, &new_items);
    keep_previews(items, &mut new_items);
    *items = new_items;
    let shown = visible(items, filter);
    let pos = at
        .and_then(|i| shown.iter().position(|&v| v == i))
        .unwrap_or_else(|| (*selected).min(shown.len().saturating_sub(1)));
    *selected = first_item(items, &shown, pos, true);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, label: &str) -> SelectItem {
        SelectItem { id: Some(id.into()), label: label.into(), ..Default::default() }
    }

    #[test]
    fn the_highlighted_item_is_found_again_by_id_under_the_same_filter() {
        use crate::app::filter_items;
        let on = |items: &[SelectItem], selected: usize| items[filter_items(items, "a")[selected]].label.clone();
        let mut items = vec![item("a", "alpha"), item("b", "beta"), item("c", "gamma")];
        // the search "a" shows all three (best match first); the user is on beta
        let mut selected = filter_items(&items, "a").iter().position(|&i| i == 1).unwrap();
        let new = vec![item("n", "a new one"), item("c", "gamma"), item("b", "beta (renamed)")];
        apply(&mut items, &mut selected, &mut vec![], 0, "a", new, vec![]);
        assert_eq!(on(&items, selected), "beta (renamed)");
        // the item is gone: the same position, clamped to what is shown
        let mut selected = 2;
        apply(&mut items, &mut selected, &mut vec![], 0, "a", vec![item("x", "a")], vec![]);
        assert_eq!(selected, 0);
    }

    #[test]
    fn tabs_keep_their_selection_and_the_active_tab_its_items() {
        let tab = |name: &str, items: Vec<SelectItem>, selected| SelectTab { name: name.into(), items, selected };
        let mut items = vec![item("1", "one"), item("2", "two")];
        let mut tabs = vec![tab("A", vec![], 0), tab("B", vec![item("x", "x"), item("y", "y")], 1)];
        let mut selected = 1;
        let new_tabs = vec![
            tab("A", vec![item("0", "zero"), item("1", "one"), item("2", "two")], 0),
            tab("B", vec![item("w", "w"), item("x", "x"), item("y", "y")], 0),
        ];
        apply(&mut items, &mut selected, &mut tabs, 0, "", vec![], new_tabs);
        assert_eq!(items.len(), 3);
        assert_eq!(items[selected].label, "two");
        assert_eq!(tabs[1].selected, 2, "still on y");
        assert!(tabs[0].items.is_empty(), "the active tab's items live in `items`");
    }
}
