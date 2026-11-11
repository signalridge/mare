//! Notice cards: queueing, merging, icons.

use crate::app::*;

/// How long a notification card stays.
pub(super) const NOTICE_LIFE: Duration = Duration::from_secs(6);
/// How long after startup the first-launch hint's card takes in the next notice.
const STARTUP_MERGE: Duration = Duration::from_secs(3);

impl App {
    /// A notice that disappears after `life` (shorter than the usual 6 s), e.g. the exit hint
    /// that lasts as long as its 2 s window.
    pub(in crate::app) fn push_notice_for(&mut self, text: &str, level: &str, life: Duration) {
        let now = Instant::now();
        let at = now.checked_sub(NOTICE_LIFE.saturating_sub(life)).unwrap_or(now);
        self.push_notice((text.into(), level.into(), at));
    }

    pub(in crate::app) fn push_notice(&mut self, n: (String, String, Instant)) {
        let mut n = n;
        // the first notice of the startup (the permissions intro) joins the first-launch
        // terminal hint's card instead of stacking a second one
        if let Some(hint) = self.startup_card.take()
            && n.1 != "error"
            && let Some(pos) = self.notices.iter().position(|(t, _, at)| *t == hint && at.elapsed() < STARTUP_MERGE)
        {
            let (_, level, _) = self.notices.remove(pos);
            n.0 = format!("{}\n{hint}", n.0);
            if level == "warning" {
                n.1 = level;
            }
            self.first_card = Some(n.0.clone());
        } else if self.started_at.elapsed() < STARTUP_MERGE && self.first_card.is_none() && n.1 != "error" {
            self.first_card = Some(n.0.clone());
        }
        // same text again: refresh instead of stacking a duplicate card
        self.notices.retain(|(t, _, _)| *t != n.0);
        self.notices.push(n);
        if self.notices.len() > 4 {
            self.notices.remove(0);
        }
    }
}

/// Notification icon for the theme's icon set (`mare.o.icons`).
pub(super) fn icon_for(theme: &Theme, kind: &str) -> &'static str {
    match (theme.icons.as_str(), kind) {
        ("nerd", "error") => "\u{f057}",
        ("nerd", "warn") => "\u{f071}",
        ("nerd", _) => "\u{f05a}",
        ("ascii", "error") => "x",
        ("ascii", "warn") => "!",
        ("ascii", _) => "i",
        (_, "error") => "✖",
        (_, "warn") => "⚠",
        _ => "ℹ",
    }
}
