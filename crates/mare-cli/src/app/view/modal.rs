//! Modal overlays: their types, highlight reports, status-bar hints. The drawn panel
//! (`modal_box`) lives in `panel`.

use crate::app::*;

mod panel;

/// Extract the first non-empty line from initial or pasted dialog search text so leading
/// newlines do not drop the query while trailing lines remain ignored in single-line search.
pub(in crate::app) fn normalize_search_text(s: &str) -> &str {
    s.split(['\r', '\n']).find(|l| !l.is_empty()).unwrap_or("")
}

pub(in crate::app) fn search_editor(initial: &str) -> Box<Editor> {
    let mut ed = Editor::new();
    let clean = normalize_search_text(initial);
    if !clean.is_empty() {
        ed.set_text(clean);
    }
    Box::new(ed)
}

pub(in crate::app) struct ModalInfoCache {
    width: usize,
    theme_gen: u64,
    static_frame: bool,
    theme: Theme,
    lines: std::sync::Arc<Vec<Line>>,
}

#[derive(Default)]
pub(in crate::app) struct ModalInfoRenderCache {
    cached: std::cell::RefCell<Option<ModalInfoCache>>,
    #[cfg(test)]
    renders: std::cell::Cell<usize>,
}

impl ModalInfoRenderCache {
    fn render_or_cached(&self, node: &Node, width: usize, theme: &Theme, frame: usize) -> std::sync::Arc<Vec<Line>> {
        if node.has_animation() || node.contains_images() {
            *self.cached.borrow_mut() = None;
            #[cfg(test)]
            self.renders.set(self.renders.get() + 1);
            return std::sync::Arc::new(render_node(node, width, theme, frame));
        }
        let tgen = mare_shared::style::theme_gen();
        let static_frame = frame == mare_tui::render::STATIC_FRAME;
        if let Some(hit) =
            self.cached.borrow().as_ref().filter(|c| {
                c.width == width && c.theme_gen == tgen && c.static_frame == static_frame && c.theme == *theme
            })
        {
            return std::sync::Arc::clone(&hit.lines);
        }
        #[cfg(test)]
        self.renders.set(self.renders.get() + 1);
        let rendered = std::sync::Arc::new(render_node(node, width, theme, frame));
        *self.cached.borrow_mut() = Some(ModalInfoCache {
            width,
            theme_gen: tgen,
            static_frame,
            theme: theme.clone(),
            lines: std::sync::Arc::clone(&rendered),
        });
        rendered
    }

    #[cfg(test)]
    pub(in crate::app) fn is_cached(&self) -> bool {
        self.cached.borrow().is_some()
    }

    #[cfg(test)]
    pub(in crate::app) fn render_count(&self) -> usize {
        self.renders.get()
    }
}

pub(in crate::app) enum Modal {
    Select {
        title: String,
        /// at the right of the top border (`mare.ui.select{title_right=…}`)
        title_right: Vec<Span>,
        /// the list's share of a wide popup next to a preview (`mare.ui.select{split=…}`)
        split: mare_shared::ui::SelectSplit,
        items: Vec<SelectItem>,
        filter: Box<Editor>,
        selected: usize,
        multi: bool,
        accept_label: Option<String>,
        allow_search: bool,
        /// tabbed views; `items`/`selected` hold the active tab's
        tabs: Vec<SelectTab>,
        tab: usize,
        /// "list" | "confirm"
        kind: String,
        /// extra action keys (`mare.ui.select{keys=…}`)
        keys: Vec<mare_shared::ui::SelectKey>,
        /// explanatory lines above the options (`mare.ui.select{body=…}`)
        body: Vec<String>,
        /// scroll offset for confirm message or `body` lines when they exceed available height
        body_scroll: usize,
        /// last measured max scroll offset for confirm message or `body` lines
        body_scroll_max: Option<usize>,
        /// scroll offset for the preview pane when it exceeds available height
        preview_scroll: usize,
        /// last measured max scroll offset for the preview pane
        preview_scroll_max: Option<usize>,
        preview_hidden: bool,
        /// `/` pressed (or typing): the border turns to the search color
        searching: bool,
        /// vim-style keys while not searching (`mare.ui.select{vim=true}`)
        vim: bool,
        /// pending count prefix for j/k (vim)
        count: usize,
        /// told the highlighted (tab, item, list_rev) when it changes (lazily loaded previews)
        highlight: Option<tokio::sync::mpsc::UnboundedSender<(usize, usize, u64)>>,
        last_hl: Option<(usize, usize)>,
        reply: Option<oneshot::Sender<Result<SelectReply, Dismissed>>>,
        /// names it for `UiCmd::SelectUpdate` (0: none)
        token: u64,
        /// unique modal id for `UiCmd::CancelModal` / `UiCmd::SelectPreview` (0: none)
        modal_id: u64,
        /// incremented on every `SelectUpdate` so stale `SelectPreview` replies are ignored
        list_rev: u64,
        filter_cache: SelectFilterCache,
        /// Tool-approval modal (`mare.ui.approve`).
        approval: bool,
        /// Subagent ID owning this approval dialog (if child-originated).
        approval_subagent_id: Option<String>,
        /// Set to `true` once this modal has been drawn at least once on screen.
        drawn: bool,
    },
    /// `?`: every key of the current context, searchable; Enter runs it (lazygit keybindings menu)
    Help {
        items: Vec<SelectItem>,
        acts: Vec<HelpAct>,
        filter: Box<Editor>,
        selected: usize,
        page_height: Option<usize>,
    },
    Input {
        title: String,
        editor: Editor,
        secret: bool,
        placeholder: String,
        reply: Option<oneshot::Sender<Result<String, Dismissed>>>,
        modal_id: u64,
        approval_subagent_id: Option<String>,
    },
    Info {
        title: String,
        node: Node,
        scroll: usize,
        scroll_max: Option<usize>,
        context: Option<String>,
        cursor: Option<(usize, usize)>,
        render_cache: ModalInfoRenderCache,
    },
}

impl Modal {
    /// Whether the active modal displays any animated node (e.g. an item preview).
    pub(in crate::app) fn has_animation(&self) -> bool {
        match self {
            Self::Select { items, filter, selected, tab, filter_cache, .. } => filter_cache
                .get(items, *tab, filter.current_line_str())
                .get(*selected)
                .and_then(|&i| items[i].preview.as_ref())
                .is_some_and(Node::has_animation),
            Self::Info { node, .. } => node.has_animation(),
            _ => false,
        }
    }

    pub(in crate::app) fn modal_id(&self) -> Option<u64> {
        match self {
            Self::Select { modal_id, .. } | Self::Input { modal_id, .. } if *modal_id != 0 => Some(*modal_id),
            _ => None,
        }
    }

    pub(in crate::app) fn approval_subagent_id(&self) -> Option<&str> {
        match self {
            Self::Select { approval_subagent_id, .. } | Self::Input { approval_subagent_id, .. } => {
                approval_subagent_id.as_deref()
            }
            _ => None,
        }
    }
}

/// What a `?` help entry does when chosen.
pub(in crate::app) enum HelpAct {
    /// Non-selectable section heading.
    Group,
    /// replay a key in the context the help was opened from
    Key(KeyEvent),
    /// run a keymap action
    Action(String),
}

impl App {
    /// Tell a select's owner which item is highlighted now, when that changed (lazily loaded
    /// preview panes: `mare.ui.select{on_highlight=…}`).
    pub(in crate::app) fn notify_highlight(&mut self) {
        if let Some(Modal::Select {
            items,
            filter,
            selected,
            tab,
            highlight: Some(h),
            last_hl,
            list_rev,
            filter_cache,
            ..
        }) = self.modal.as_mut()
            && let Some(&i) = filter_cache.get(items, *tab, filter.current_line_str()).get(*selected)
            && items[i].is_selectable()
            && *last_hl != Some((*tab, i))
        {
            *last_hl = Some((*tab, i));
            let _ = h.send((*tab, i, *list_rev));
        }
    }

    /// Keymap context chain for a `Modal::Info` overlay, falling back to `["info"]` if a custom
    /// plugin subcontext was removed while the overlay remained open.
    pub(in crate::app) fn info_context_chain(&self, context: Option<&str>) -> Vec<String> {
        context
            .and_then(|c| self.keymap.chain_for(c).ok())
            .map(|v| v.into_iter().map(str::to_owned).collect())
            .unwrap_or_else(|| vec!["info".to_string()])
    }

    pub(super) fn modal_hint_entry(&self, actions: &[&str], chain: &[&str], label: &str) -> Option<(String, String)> {
        let keys: Vec<String> = actions
            .iter()
            .filter_map(|a| self.keymap.hint(a, chain).first().map(|k| mare_shared::bindings::key_label(k)))
            .collect();
        if keys.is_empty() {
            return None;
        }
        let sep = if keys.iter().all(|s| s.chars().count() == 1) { "" } else { "/" };
        Some((keys.join(sep), label.to_owned()))
    }

    /// Key hints for the status bar while an overlay is open (lazygit options bar).
    pub(super) fn modal_hints(&self) -> Vec<(String, String)> {
        let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
        let mut h = Vec::new();
        fn push(out: &mut Vec<(String, String)>, item: Option<(String, String)>) {
            if let Some(entry) = item {
                out.push(entry);
            }
        }
        match &self.modal {
            Some(Modal::Select { kind, accept_label, selected, .. }) if kind == "confirm" => {
                let c = &["confirm"];
                push(&mut h, self.modal_hint_entry(&["confirm.yes"], c, &tx.tr("yes")));
                push(&mut h, self.modal_hint_entry(&["confirm.no"], c, &tx.tr("no")));
                push(&mut h, self.modal_hint_entry(&["confirm.toggle"], c, &tx.tr("choose")));
                let accept_default = tx.tr("confirm");
                let accept = accept_label.as_deref().unwrap_or(accept_default.as_ref());
                if !accept.is_empty() {
                    let label = if *selected == 0 { accept } else { accept_default.as_ref() };
                    push(&mut h, self.modal_hint_entry(&["confirm.accept"], c, label));
                }
                push(&mut h, self.modal_hint_entry(&["confirm.cancel"], c, &tx.tr("cancel")));
            }
            Some(Modal::Select {
                tabs,
                searching,
                vim,
                multi,
                allow_search,
                accept_label,
                items,
                filter,
                selected,
                tab,
                body_scroll_max,
                filter_cache,
                approval,
                ..
            }) => {
                let c = crate::app::input::select_chain(*searching, *vim, *approval);
                let accept_default = if *multi { tx.tr("apply") } else { tx.tr("select") };
                let accept = accept_label.as_deref().unwrap_or(accept_default.as_ref());
                if !accept.is_empty() {
                    push(&mut h, self.modal_hint_entry(&["select.accept"], c, accept));
                }
                if *multi && !*searching {
                    push(&mut h, self.modal_hint_entry(&["select.toggle"], c, &tx.tr("toggle")));
                }
                let mut movement = self.modal_hint_entry(&["select.up", "select.down"], c, &tx.tr("move"));
                if *vim
                    && !*searching
                    && self.keymap.hint("select.up", c).contains(&"k")
                    && self.keymap.hint("select.down", c).contains(&"j")
                    && let Some((keys, _)) = &mut movement
                {
                    keys.push_str("/jk");
                }
                push(&mut h, movement);
                if *searching {
                    push(&mut h, self.modal_hint_entry(&["select.back"], c, &tx.tr("clear search")));
                } else if *allow_search {
                    push(&mut h, self.modal_hint_entry(&["select.search"], c, &tx.tr("search")));
                }
                if filter_cache
                    .get(items, *tab, filter.current_line_str())
                    .get(*selected)
                    .is_some_and(|&i| items[i].preview.is_some())
                {
                    push(
                        &mut h,
                        self.modal_hint_entry(&["select.preview_up", "select.preview_down"], c, &tx.tr("preview")),
                    );
                    if !*approval {
                        push(&mut h, self.modal_hint_entry(&["select.toggle_preview"], c, &tx.tr("toggle preview")));
                    }
                }
                if body_scroll_max.is_some_and(|m| m > 0) {
                    push(&mut h, self.modal_hint_entry(&["select.body_up", "select.body_down"], c, &tx.tr("scroll")));
                }
                if tabs.len() > 1 {
                    push(&mut h, self.modal_hint_entry(&["select.tab_next"], c, &tx.tr("switch tab")));
                }
                if *approval {
                    push(&mut h, self.modal_hint_entry(&["select.transcript"], c, &tx.tr("transcript")));
                }
                if !*searching {
                    push(&mut h, self.modal_hint_entry(&["select.back"], c, &tx.tr("cancel")));
                }
                push(&mut h, self.modal_hint_entry(&["select.help"], c, &tx.tr("all keys")));
            }
            Some(Modal::Help { .. }) => {
                let c = &["help"];
                push(&mut h, self.modal_hint_entry(&["help.accept"], c, &tx.tr("run")));
                h.push((tx.tr("type").into_owned(), tx.tr("search").into_owned()));
                push(&mut h, self.modal_hint_entry(&["help.cancel"], c, &tx.tr("back")));
            }
            Some(Modal::Input { .. }) => {
                let chain = self.keymap.chain_for("input").unwrap_or_else(|_| vec!["input", "text"]);
                for (act, label) in [("input.accept", tx.tr("confirm")), ("input.cancel", tx.tr("cancel"))] {
                    if let Some(k) = self.keymap.hint(act, &chain).first() {
                        h.push((mare_shared::bindings::key_label(k), label.into_owned()));
                    }
                }
            }
            Some(Modal::Info { context, scroll_max, .. }) => {
                let owned = self.info_context_chain(context.as_deref());
                let chain: Vec<&str> = owned.iter().map(String::as_str).collect();
                if scroll_max.is_some_and(|m| m > 0) {
                    push(&mut h, self.modal_hint_entry(&["info.up", "info.down"], &chain, &tx.tr("scroll")));
                }
                if context.is_some() {
                    push(&mut h, self.modal_hint_entry(&["info.close"], &chain, &tx.tr("close")));
                } else {
                    h.push((tx.tr("any key").into_owned(), tx.tr("close").into_owned()));
                }
            }
            None if self.select.active() => {
                h.push((tx.tr("drag").into_owned(), tx.tr("select text").into_owned()));
                h.push((tx.tr("release").into_owned(), tx.tr("copy").into_owned()));
                let owned = self.current_editor_chain();
                let chain: Vec<&str> = owned.iter().map(String::as_str).collect();
                push(&mut h, self.modal_hint_entry(&["interrupt"], &chain, &tx.tr("cancel")));
            }
            None => {}
        }
        h
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn approval_modal_view_sanitizes_title_tabs_body_and_item_labels() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let opts = HostOptions {
                    cwd: dir.path().to_path_buf(),
                    mode: mare_plugin::Mode::Tui,
                    config: serde_json::json!({ "plugins": { "onboarding": { "plugins": false } } }),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({}),
                    no_user_plugins: true,
                };
                let ui = UiShared::new();
                let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
                *ui.tx.write().unwrap() = Some(ui_tx);
                let host = Host::with_ui(opts, ui.clone()).await.unwrap();
                let (app_tx, _app_rx) = mpsc::unbounded_channel();
                let mut app = App::new(host.clone(), ui, app_tx, 100, 30);
                let (tx, _rx) = tokio::sync::oneshot::channel();
                app.handle_cmd(UiCmd::Select {
                    title: "Title\x1b[31m\u{202e}Check".into(),
                    title_right: vec![],
                    split: mare_shared::ui::SelectSplit::default(),
                    items: vec![],
                    selected: 0,
                    multi: false,
                    accept_label: None,
                    allow_search: false,
                    filter: String::new(),
                    tabs: vec![
                        mare_shared::ui::SelectTab {
                            name: "Tab\u{202e}One".into(),
                            items: vec![SelectItem {
                                label: "Allow\x1b[31m\u{202e}\u{200b}Once\u{200d}1".into(),
                                detail: Some("det\u{e0041}\u{200c}ok".into()),
                                ..Default::default()
                            }],
                            selected: 0,
                        },
                        mare_shared::ui::SelectTab {
                            name: "TabTwo".into(),
                            items: vec![SelectItem { label: "two".into(), ..Default::default() }],
                            selected: 0,
                        },
                    ],
                    tab: 0,
                    kind: String::new(),
                    keys: vec![],
                    body: vec!["Body\x1b[2J\u{202a}Line\u{200c}X".into()],
                    vim: false,
                    highlight: None,
                    reply: tx,
                    token: 0,
                    modal_id: 0,
                    approval: true,
                    approval_subagent_id: None,
                    background: false,
                    preserve_selection: false,
                });
                let theme = Theme::default();
                let (lines, _, _) = app.modal_box(100, 24, &theme, 0);
                let rendered: String = lines
                    .iter()
                    .map(|l| l.spans.iter().map(|s| s.text.as_str()).collect::<String>())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(rendered.contains("TitleCheck"), "{rendered}");
                assert!(rendered.contains("TabOne"), "{rendered}");
                assert!(rendered.contains("BodyLine\u{200c}X"), "{rendered}");
                assert!(rendered.contains("AllowOnce\u{200d}1"), "{rendered}");
                assert!(rendered.contains("det\u{200c}ok"), "{rendered}");
                for bad in ['\x1b', '\u{202e}', '\u{202a}', '\u{200b}', '\u{e0041}'] {
                    assert!(!rendered.contains(bad), "modal output leaked {bad:?}:\n{rendered}");
                }
                let _ = host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn static_info_modal_caches_rendered_diffs_across_scroll_frames_and_skips_animated_or_image_modals() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let opts = HostOptions {
                    cwd: dir.path().to_path_buf(),
                    mode: mare_plugin::Mode::Tui,
                    config: serde_json::json!({ "plugins": { "onboarding": { "plugins": false } } }),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({}),
                    no_user_plugins: true,
                };
                let ui = UiShared::new();
                let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
                *ui.tx.write().unwrap() = Some(ui_tx);
                let host = Host::with_ui(opts, ui.clone()).await.unwrap();
                let (app_tx, _app_rx) = mpsc::unbounded_channel();
                let mut app = App::new(host.clone(), ui, app_tx, 100, 30);
                let mut theme = Theme::default();

                // 1. Static /diff-like Modal::Info with 150 distinct Node::Diff items renders once across
                // scroll & frame ticks, invalidating only on width/theme/reduce-motion changes.
                let diffs: Vec<Node> = (0..150)
                    .map(|i| Node::Diff {
                        old: format!("let old_{i}: usize = {i};\n"),
                        new: format!("let new_{i}: usize = {};\n", i + 1),
                        path: Some(format!("src/file_{i}.rs")),
                    })
                    .collect();
                app.handle_cmd(UiCmd::Overlay {
                    title: "Changes by turn".into(),
                    node: Node::Lines(diffs),
                    context: None,
                    cursor: None,
                });

                let (initial, _, _) = app.modal_box(100, 24, &theme, 0);
                let plain = |ls: &[Line]| ls.iter().map(|l| l.plain()).collect::<Vec<_>>().join("\n");
                assert!(plain(&initial).contains("old_0"), "first frame must render top diff");

                for step in 1..=12 {
                    if let Some(Modal::Info { scroll, .. }) = &mut app.modal {
                        *scroll = step * 15;
                    }
                    let (scrolled, _, _) = app.modal_box(100, 24, &theme, step);
                    assert!(
                        plain(&scrolled).contains(&format!("old_{}:", step * 5)),
                        "scroll step {step} must show diff {}",
                        step * 5
                    );
                }
                let Some(Modal::Info { render_cache, .. }) = &app.modal else { panic!("expected Info modal") };
                assert!(render_cache.is_cached());
                assert_eq!(render_cache.render_count(), 1, "scrolling static Modal::Info must not re-render node tree");

                let _ = app.modal_box(80, 24, &theme, 13);
                let Some(Modal::Info { render_cache, .. }) = &app.modal else { panic!("expected Info modal") };
                assert_eq!(render_cache.render_count(), 2, "width change must invalidate Info modal cache");

                theme.set_style("MareText", Style::new().fg(Color::Rgb(10, 20, 30)));
                let _ = app.modal_box(80, 24, &theme, 14);
                let Some(Modal::Info { render_cache, .. }) = &app.modal else { panic!("expected Info modal") };
                assert_eq!(render_cache.render_count(), 3, "theme change must invalidate Info modal cache");

                let _ = app.modal_box(80, 24, &theme, mare_tui::render::STATIC_FRAME);
                let Some(Modal::Info { render_cache, .. }) = &app.modal else { panic!("expected Info modal") };
                assert_eq!(render_cache.render_count(), 4, "STATIC_FRAME toggle must invalidate Info modal cache");

                // 2. Animated Modal::Info stays uncached and advances frame glyphs.
                app.handle_cmd(UiCmd::Overlay {
                    title: "Working".into(),
                    node: Node::Spinner(Line::raw("busy")),
                    context: None,
                    cursor: None,
                });
                let (f0, _, _) = app.modal_box(100, 24, &theme, 0);
                let (f1, _, _) = app.modal_box(100, 24, &theme, 1);
                assert_ne!(plain(&f0), plain(&f1), "animated Modal::Info must advance spinner frames");
                let Some(Modal::Info { render_cache, .. }) = &app.modal else { panic!("expected Info modal") };
                assert!(!render_cache.is_cached(), "animated Modal::Info must never be blanket-cached");
                assert_eq!(render_cache.render_count(), 2);

                // 3. Image-bearing Modal::Info stays uncached.
                app.handle_cmd(UiCmd::Overlay {
                    title: "Preview".into(),
                    node: Node::Image {
                        image_id: 99,
                        resource: None,
                        fallback: None,
                        path: Some("preview.png".into()),
                        bytes: None,
                        max_rows: 2,
                        max_cols: 8,
                    },
                    context: None,
                    cursor: None,
                });
                let _ = app.modal_box(100, 24, &theme, 0);
                let _ = app.modal_box(100, 24, &theme, 1);
                let Some(Modal::Info { render_cache, .. }) = &app.modal else { panic!("expected Info modal") };
                assert!(!render_cache.is_cached(), "image-bearing Modal::Info must never be blanket-cached");
                assert_eq!(render_cache.render_count(), 2);

                let _ = host.shutdown().await;
            })
            .await;
    }
}
