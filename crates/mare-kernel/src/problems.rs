//! The problems a kernel keeps for `/plugins`, `/status` and `mare doctor` beyond plugin start
//! failures: runtime errors of plugin handlers (listeners, tasks, timers, dispose hooks),
//! notified once and counted after that (SPEC §3.6 part five, like WezTerm's single error
//! window), and the clean-up a successful full reload does.

use crate::Kernel;

impl Kernel {
    /// Drop the problems `keep` rejects (a successful full reload clears what startup reported).
    pub fn retain_problems(&self, keep: impl Fn(&str) -> bool) {
        self.st().problems.retain(|p| keep(p));
    }

    /// Forget the counted handler errors and their problem lines (a successful full reload).
    pub fn clear_handler_errors(&self) {
        let mut st = self.st();
        let heads: Vec<String> = st.handler_errors.keys().map(|(p, w)| handler_error_head(p, w)).collect();
        st.problems.retain(|p| !heads.iter().any(|h| p.starts_with(h.as_str())));
        st.handler_errors.clear();
    }

    /// Count a runtime error of `plugin`'s `what` (a listener, task, timer, dispose hook): the
    /// problem line names it with the latest error and how often it happened. Returns whether
    /// this is the first one (only that one is logged and notified; the plugin stays loaded).
    pub(crate) fn count_handler_error(&self, plugin: &str, what: &str, err: &str) -> bool {
        let mut st = self.st();
        let n = {
            let n = st.handler_errors.entry((plugin.to_string(), what.to_string())).or_insert(0);
            *n += 1;
            *n
        };
        let head = handler_error_head(plugin, what);
        let line = if n == 1 { format!("{head}: {err}") } else { format!("{head} ({n} times, the last): {err}") };
        match st.problems.iter_mut().find(|p| p.starts_with(head.as_str())) {
            Some(p) => *p = line,
            None => st.problems.push(line),
        }
        n == 1
    }
}

/// The problem-line prefix of a counted handler error.
fn handler_error_head(plugin: &str, what: &str) -> String {
    format!("plugin {plugin}: {what} failed")
}
