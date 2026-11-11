//! Sub-agent approvals waiting their turn (SPEC §5.9 part six, §6.3): the parent answers its
//! children's requests one dialog at a time, in arrival order; the host announces the waiting
//! ones as `agent/approval-queue { pending = [origin, …] }` and this keeps them for one line at
//! the bottom of the screen — `! approval needed: <child> (+N)` — while they wait. After Codex
//! `tui/src/bottom_pane/pending_thread_approvals.rs:40-55` (a red `!` and the thread that needs
//! an approval), drawn in mare's own colors.

use std::sync::Arc;

use mare_host::Host;
use mare_shared::style::*;

/// The labels of the sub-agents waiting for an approval, oldest first.
#[derive(Default)]
pub struct PendingApprovals {
    labels: Vec<String>,
}

/// What the line calls a waiting request: its label (or agent id), and the run it belongs to.
pub fn label_of(origin: &serde_json::Value) -> String {
    let s = |k: &str| origin.get(k).and_then(|v| v.as_str()).filter(|v| !v.is_empty());
    let l = s("label").or_else(|| s("agent_id")).unwrap_or("sub-agent");
    match s("run_id") {
        Some(r) => format!("{l} · run {r}"),
        None => l.to_string(),
    }
}

impl PendingApprovals {
    pub fn set(&mut self, labels: Vec<String>) {
        self.labels = labels;
    }

    /// `None` when nobody waits.
    pub fn line(&self, theme: &Theme) -> Option<Line> {
        let first = self.labels.first()?;
        let mut l = Line::new(vec![
            Span::styled("! ", theme.style("MareNotifyWarn").bold()),
            Span::styled("approval needed: ", theme.fg("MareMuted")),
            Span::styled(first.clone(), theme.style("MareTitle")),
        ]);
        if self.labels.len() > 1 {
            l.push(Span::styled(format!(" (+{})", self.labels.len() - 1), theme.fg("MareDim")));
        }
        l.push(Span::styled("  · answered in order", theme.fg("MareDim")));
        Some(l)
    }
}

/// Listen for `agent/approval-queue` on the host's kernel; `send` gets the waiting labels.
pub fn listen(host: &Arc<Host>, send: impl Fn(Vec<String>) + Send + 'static) -> mlua::Result<u64> {
    let root = mare_kernel::root_ctx(&host.kernel)?;
    let root_id = root.borrow::<mare_kernel::Ctx>()?.id;
    let f = host.lua().create_function(move |lua, ev: mlua::Value| {
        let ev = mare_shared::lua::lua_to_json(lua, ev).unwrap_or_default();
        let labels =
            ev.get("pending").and_then(|p| p.as_array()).map(|a| a.iter().map(label_of).collect()).unwrap_or_default();
        send(labels);
        Ok(())
    })?;
    host.kernel.on(root_id, "agent/approval-queue", f, -1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_line_names_the_oldest_and_counts_the_rest() {
        let theme = Theme::default();
        let mut p = PendingApprovals::default();
        assert!(p.line(&theme).is_none(), "nobody waits: no line");
        p.set(vec![label_of(&serde_json::json!({ "label": "explorer", "run_id": "2" })), "agent-3".into()]);
        let text: String = p.line(&theme).unwrap().spans.iter().map(|s| s.text.clone()).collect();
        assert_eq!(text, "! approval needed: explorer · run 2 (+1)  · answered in order");
        p.set(vec![label_of(&serde_json::json!({ "agent_id": "agent-4" }))]);
        let text: String = p.line(&theme).unwrap().spans.iter().map(|s| s.text.clone()).collect();
        assert!(text.contains("agent-4") && !text.contains("(+"), "{text}");
    }
}
