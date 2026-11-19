//! Lua shell components (KeyHints, Select:frame, Confirm) and their caches.

use crate::app::*;

/// A list overlay's frame as described by `mare.ui.Select:frame` (the core adds rows, search
/// text and the count).
#[derive(Clone)]
pub(in crate::app) struct SelectFrame {
    pub(super) title: Vec<Span>,
    pub(super) border: String,
    pub(super) search: Vec<Span>,
    pub(super) cursor: Vec<Span>,
    pub(super) empty: Line,
    pub(super) footer_style: String,
    pub(super) preview_title: Vec<Span>,
    pub(super) preview_border: String,
}

/// The value cached for `key`, or `make()`'s (cached too, a failure included, so a broken
/// component costs one call per input change, not one per frame).
fn cached<T: Clone>(
    cell: &std::cell::RefCell<Option<(String, Option<T>)>>,
    key: String,
    make: impl FnOnce() -> Option<T>,
) -> Option<T> {
    if let Some((k, v)) = cell.borrow().as_ref()
        && *k == key
    {
        return v.clone();
    }
    let v = make();
    *cell.borrow_mut() = Some((key, v));
    cell.borrow().as_ref().and_then(|(_, v)| v.clone())
}

/// The spans of a one-line node (a Line or Span from Lua).
fn node_spans(n: Node) -> Vec<Span> {
    match n {
        Node::Line(l) => l.spans,
        Node::Paragraph { line, .. } => line.spans,
        Node::Lines(items) => items.into_iter().flat_map(node_spans).collect(),
        _ => vec![],
    }
}

impl App {
    /// Call a Lua shell component: `mare.ui.<comp>:<method>(args…)` (SPEC §6.3.1: the key hint
    /// line, tabs, select / confirm popups are Lua components; Lua describes, the core draws).
    /// `None` when it's missing or fails (logged): the caller draws its built-in default.
    fn lua_component(&self, comp: &str, method: &str, args: &[serde_json::Value]) -> Option<mlua::Value> {
        let lua = self.host.lua();
        let call = || -> mlua::Result<mlua::Value> {
            let ui: mlua::Table = lua.globals().get::<mlua::Table>("mare")?.get("ui")?;
            let c: mlua::Table = ui.get(comp)?;
            let f: mlua::Function = c.get(method)?;
            let mut a = mlua::MultiValue::new();
            a.push_back(mlua::Value::Table(c));
            for v in args {
                a.push_back(mare_shared::lua::json_to_lua(lua, v)?);
            }
            f.call(a)
        };
        match call() {
            Ok(v) if !v.is_nil() => Some(v),
            Ok(_) => None,
            Err(e) => {
                self.record_component_failure(comp, method, &e.to_string());
                None
            }
        }
    }

    fn clear_component_failure(&self, comp: &str, method: &str) {
        self.failed_components.borrow_mut().remove(&(comp.to_string(), method.to_string()));
    }

    fn record_component_failure(&self, comp: &str, method: &str, err: &str) {
        tracing::warn!("mare.ui.{comp}:{method}: {err}");
        if self.failed_components.borrow_mut().insert((comp.to_string(), method.to_string())) {
            self.component_notices.borrow_mut().push(format!("mare.ui.{comp}:{method} failed: {err}"));
        }
    }

    pub(super) fn flush_component_notices(&mut self) {
        let mut msgs = self.component_notices.borrow_mut();
        for msg in msgs.drain(..) {
            self.notices.push((msg, "warning".into(), Instant::now()));
        }
    }

    /// The working line through `mare.ui.Working:render(info)` when a plugin gives it one (a
    /// node, usually a Row with Frames: the core animates it); `None` keeps the built-in line.
    /// Asked again only when what it shows changes (label, detail, the elapsed second, hints,
    /// theme, colour mode, `still`). `still` (reduce_motion): only still frames are drawn, so the
    /// component may leave the animation frames out.
    pub(super) fn working_node(
        &self,
        label: &str,
        detail: Option<&str>,
        secs: u64,
        hints: &[String],
        still: bool,
        theme: &Theme,
    ) -> Option<Node> {
        let color = match self.renderer.color {
            ColorMode::TrueColor => "truecolor",
            ColorMode::Ansi256 => "256",
            ColorMode::NoColor => "none",
        };
        let key = format!("{}|{color}|{label}|{detail:?}|{secs}|{hints:?}|{still}", mare_shared::style::theme_gen());
        cached(&self.working_cache, key, || {
            let info = serde_json::json!({
                "label": label, "detail": detail, "secs": secs, "hints": hints, "color": color, "still": still,
            });
            let v = self.lua_component("Working", "render", &[info])?;
            match mare_binding::ui::node_from(theme, v) {
                Ok(n) => {
                    self.clear_component_failure("Working", "render");
                    Some(n)
                }
                Err(e) => {
                    self.record_component_failure("Working", "render", &e.to_string());
                    None
                }
            }
        })
    }

    /// The status bar's key hints through `mare.ui.KeyHints:render`.
    pub(super) fn hints_line(&self, hints: &[(String, String)], theme: &Theme) -> Option<Line> {
        let key = format!("{}|{hints:?}", mare_shared::style::theme_gen());
        cached(&self.hints_cache, key, || {
            let list: Vec<serde_json::Value> =
                hints.iter().map(|(k, d)| serde_json::json!({ "key": k, "desc": d })).collect();
            let v = self.lua_component("KeyHints", "render", &[serde_json::Value::Array(list)])?;
            match mare_binding::ui::node_from(theme, v) {
                Ok(n) => {
                    self.clear_component_failure("KeyHints", "render");
                    Some(Line::new(node_spans(n)))
                }
                Err(e) => {
                    self.record_component_failure("KeyHints", "render", &e.to_string());
                    None
                }
            }
        })
    }

    /// A list overlay's frame through `mare.ui.Select:frame` (built-in default without it).
    pub(super) fn select_frame(
        &self,
        title: &str,
        tabs: &[String],
        tab: usize,
        searching: bool,
        theme: &Theme,
    ) -> SelectFrame {
        let key = format!("{}|{title}|{tabs:?}|{tab}|{searching}", mare_shared::style::theme_gen());
        let lua = cached(&self.frame_cache, key, || {
            let s = serde_json::json!({ "title": title, "tabs": tabs, "tab": tab + 1, "searching": searching });
            let v = self.lua_component("Select", "frame", &[s])?;
            let mlua::Value::Table(t) = v else {
                self.record_component_failure("Select", "frame", "expected table");
                return None;
            };
            self.clear_component_failure("Select", "frame");
            let spans = |k: &str| {
                t.get::<mlua::Value>(k).ok().and_then(|v| mare_binding::ui::node_from(theme, v).ok()).map(node_spans)
            };
            let style = |k: &str, d: &str| t.get::<Option<String>>(k).ok().flatten().unwrap_or_else(|| d.into());
            Some(SelectFrame {
                title: spans("title").unwrap_or_default(),
                border: style("border", "MareBorderActive"),
                search: spans("search").unwrap_or_default(),
                cursor: spans("cursor").unwrap_or_default(),
                empty: Line::new(spans("empty").unwrap_or_default()),
                footer_style: style("footer_style", "MareDim"),
                preview_title: spans("preview_title").unwrap_or_default(),
                preview_border: style("preview_border", "MareBorder"),
            })
        });
        lua.unwrap_or_else(|| {
            // built-in default (the same look as the Lua component's)
            let title = if tabs.len() > 1 {
                let mut t = vec![];
                for (i, name) in tabs.iter().enumerate() {
                    if i > 0 {
                        t.push(Span::styled(" │ ", theme.style("MareBorder")));
                    }
                    let st = if i == tab { theme.style("MareTitle") } else { theme.style("MareDim") };
                    t.push(Span::styled(name.clone(), st));
                }
                if !title.is_empty() {
                    t.insert(0, Span::styled(format!("{title}  "), theme.style("MareMuted")));
                }
                t
            } else {
                vec![Span::styled(title.to_string(), theme.style("MareTitle"))]
            };
            SelectFrame {
                title,
                border: if searching { "MareBorderSearch" } else { "MareBorderActive" }.into(),
                search: vec![Span::styled("/ ", theme.style("MareBorderSearch"))],
                cursor: vec![Span::styled("▏", theme.style("MareBorderSearch"))],
                empty: Line::styled("(no matches)", theme.fg("MareDim")),
                footer_style: "MareDim".into(),
                preview_title: vec![Span::styled("Preview", theme.style("MareMuted"))],
                preview_border: "MareBorder".into(),
            }
        })
    }

    /// The confirm dialog's rows (`pop_w` wide) through `mare.ui.Confirm:render`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn confirm_rows(
        &self,
        prompt: &str,
        yes: &str,
        no: &str,
        selected: usize,
        pop_w: usize,
        theme: &Theme,
        frame: usize,
    ) -> Option<Vec<Line>> {
        let still = frame == STATIC_FRAME;
        let key = format!("{}|{pop_w}|{selected}|{prompt}|{yes}|{no}|{still}", mare_shared::style::theme_gen());
        let node = cached(&self.confirm_cache, key, || {
            let c = serde_json::json!({
                "prompt": prompt, "yes": yes, "no": no, "selected": selected.min(1) + 1, "width": pop_w,
            });
            let v = self.lua_component("Confirm", "render", &[c])?;
            let node = match mare_binding::ui::node_from(theme, v) {
                Ok(n) => n,
                Err(e) => {
                    self.record_component_failure("Confirm", "render", &e.to_string());
                    return None;
                }
            };
            let check = render_node(&node, pop_w, theme, frame);
            if check.is_empty() || check.iter().all(|l| l.spans.is_empty()) {
                self.record_component_failure("Confirm", "render", "returned empty node");
                return None;
            }
            self.clear_component_failure("Confirm", "render");
            Some(node)
        });
        self.confirm_has_anim.set(node.as_ref().is_some_and(Node::has_animation));
        let node = node?;
        Some(render_node(&node, pop_w, theme, frame))
    }
}
