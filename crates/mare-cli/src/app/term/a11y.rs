//! Startup OS accessibility probe (screen reader and system reduce-motion).

use mare_binding::platform::{A11yPrefs, probe_a11y};

use crate::app::*;

/// Upper bound on the startup OS accessibility probe (Codex's detection bound).
pub(super) const A11Y_TIMEOUT: Duration = Duration::from_millis(450);

/// Start the OS accessibility probe off the first-frame path.
pub(in crate::app) fn start_a11y_probe(app: &App) {
    let tx = app.app_tx.clone();
    tokio::task::spawn_local(async move {
        let prefs = tokio::time::timeout(A11Y_TIMEOUT, probe_a11y()).await.unwrap_or_default();
        let _ = tx.send(AppMsg::A11y(prefs));
    });
}

impl App {
    /// Store the OS accessibility answer and re-publish caps only after the first publish and
    /// only when at least one fact is known.
    pub(in crate::app) fn apply_a11y(&mut self, prefs: A11yPrefs) {
        self.a11y = prefs;
        // Before the first publish, the pending publish_caps picks the stored value up.
        // All-unknown changes nothing, so there is nothing to re-publish.
        if self.caps_published && (prefs.screen_reader.is_some() || prefs.prefers_reduced_motion.is_some()) {
            self.publish_caps(&self.probe_state.clone());
        }
    }
}
