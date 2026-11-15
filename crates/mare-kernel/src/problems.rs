//! The problems a kernel keeps for `/plugins`, `/status` and `mare doctor` beyond plugin start
//! failures: runtime errors of plugin handlers (listeners, tasks, timers, dispose hooks), each
//! one logged and notified (`kernel/error`: the frontend shows it under the turn's prompt, or as
//! a notice outside a turn — SPEC §3.6 part five, like Claude Code's hook errors), one problem
//! line per handler with its latest error, and the clean-up a successful full reload does.

use crate::Kernel;

impl Kernel {
    pub fn problems(&self) -> Vec<String> {
        self.st().problems.clone()
    }

    /// Record a startup problem from outside the plugin system (e.g. a package that couldn't be
    /// installed); shown with the plugin problems.
    pub fn add_problem(&self, msg: String) {
        self.st().problems.push(msg);
    }

    /// A failure outside an event callback (a background task, a timer, a dispose hook): logged
    /// and shown in the UI through `kernel/error` (SPEC §3.2 错误隔离).
    pub fn notify_error(&self, plugin: &str, what: &str, err: &str) {
        self.handler_failed(plugin, what, None, err);
    }

    /// Drop the problems `keep` rejects (a successful full reload clears what startup reported).
    pub fn retain_problems(&self, keep: impl Fn(&str) -> bool) {
        self.st().problems.retain(|p| keep(p));
    }

    /// Forget the handler errors and their problem lines (a successful full reload).
    pub fn clear_handler_errors(&self) {
        let mut st = self.st();
        let heads: Vec<String> = st.handler_errors.iter().map(|(p, w)| handler_error_head(p, w)).collect();
        st.problems.retain(|p| !heads.iter().any(|h| p.starts_with(h.as_str())));
        st.handler_errors.clear();
    }

    /// Record a runtime error of `plugin`'s `what` (a listener, task, timer, dispose hook): its
    /// problem line names it with the latest error. The plugin stays loaded.
    fn record_handler_error(&self, plugin: &str, what: &str, err: &str) {
        let mut st = self.st();
        st.handler_errors.insert((plugin.to_string(), what.to_string()));
        let head = handler_error_head(plugin, what);
        let line = format!("{head}: {err}");
        match st.problems.iter_mut().find(|p| p.starts_with(head.as_str())) {
            Some(p) => *p = line,
            None => st.problems.push(line),
        }
    }

    /// Record a handler error, log it and tell the frontends, every time (`kernel/error
    /// {message, plugin, event, what, error}`; `error` is the first line without mlua's prefix
    /// and the traceback). `event` is the failing listener's event, if it was one; an error of a
    /// `kernel/error` listener itself is only recorded and logged (no loop).
    pub(crate) fn handler_failed(&self, plugin: &str, what: &str, event: Option<&str>, err: &str) {
        self.record_handler_error(plugin, what, err);
        let msg = format!("[{plugin}] {what} failed: {err}");
        tracing::warn!("{msg}");
        // a callback aborted by the watchdog marks its plugin as errored (shown by /status,
        // doctor and the UI's kernel/error notice)
        if err.contains("watchdog:") {
            let place = match event {
                Some(ev) => format!("in `{ev}`"),
                None => format!("in a {what}"),
            };
            let line = format!("plugin {plugin} errored: aborted by the watchdog {place}");
            let mut st = self.st();
            if !st.problems.contains(&line) {
                st.problems.push(line);
            }
        }
        if event == Some("kernel/error") {
            return;
        }
        let Ok(t) = self.lua().create_table() else { return };
        let _ = t.set("message", msg);
        let _ = t.set("plugin", plugin);
        let _ = t.set("event", event.unwrap_or(what));
        let _ = t.set(
            "what",
            match event {
                Some(ev) => format!("hook `{ev}`"),
                None => what.to_string(),
            },
        );
        let _ = t.set("error", first_line(err));
        let k = self.clone();
        // fire and forget: no recursion into the emit that failed
        mare_shared::authority::spawn_local(async move {
            k.emit("kernel/error", mlua::MultiValue::from_vec(vec![mlua::Value::Table(t)])).await;
        });
    }
}

/// The problem-line prefix of a handler error.
fn handler_error_head(plugin: &str, what: &str) -> String {
    format!("plugin {plugin}: {what} failed")
}

/// An error's first line for the screen: no traceback, no mlua "runtime error: " prefix.
fn first_line(err: &str) -> String {
    let mut line = err.lines().next().unwrap_or("").trim();
    while let Some(rest) = line.strip_prefix("runtime error: ") {
        line = rest;
    }
    line.to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn first_line_drops_prefixes_and_traceback() {
        let e = "runtime error: init.lua:3: boom\nstack traceback:\n\t[C]: in ?";
        assert_eq!(super::first_line(e), "init.lua:3: boom");
    }
}
