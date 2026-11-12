//! Notice cards: queueing, merging, icons.

use crate::app::*;

/// How long a notification card stays.
const NOTICE_LIFE: Duration = Duration::from_secs(6);
/// How long after startup the first-launch hint's card takes in the next notice.
const STARTUP_MERGE: Duration = Duration::from_secs(3);

/// Notification cards (SPEC §6.3.1) and the first-run card's merge state (written only here).
pub(in crate::app) struct Notices {
    /// notification cards (newest last), auto-dismissed
    cards: Vec<(String, String, Instant)>,
    /// the first-launch terminal hint (Windows), while its card can still take in the next
    /// startup notice: one first-run card, not a stack that pushes the conversation up
    startup_card: Option<String>,
    /// the first notice of the startup (the first-run card) and when the app started
    first_card: Option<String>,
    started_at: Instant,
}

impl Notices {
    /// Windows: one-time hint about the console host / Windows Terminal keys (SPEC §2.2)
    pub(in crate::app) fn new(startup_hint: Option<String>) -> Self {
        Self {
            cards: startup_hint.iter().map(|h| (h.clone(), "warning".to_string(), Instant::now())).collect(),
            startup_card: startup_hint.clone(),
            first_card: startup_hint,
            started_at: Instant::now(),
        }
    }

    /// A notice that disappears after `life` (shorter than the usual 6 s), e.g. the exit hint
    /// that lasts as long as its 2 s window.
    pub(in crate::app) fn push_for(&mut self, text: &str, level: &str, life: Duration) {
        let now = Instant::now();
        let at = now.checked_sub(NOTICE_LIFE.saturating_sub(life)).unwrap_or(now);
        self.push((text.into(), level.into(), at));
    }

    pub(in crate::app) fn push(&mut self, n: (String, String, Instant)) {
        let mut n = n;
        // the first notice of the startup (the permissions intro) joins the first-launch
        // terminal hint's card instead of stacking a second one
        if let Some(hint) = self.startup_card.take()
            && n.1 != "error"
            && let Some(pos) = self.cards.iter().position(|(t, _, at)| *t == hint && at.elapsed() < STARTUP_MERGE)
        {
            let (_, level, _) = self.cards.remove(pos);
            n.0 = format!("{}\n{hint}", n.0);
            if level == "warning" {
                n.1 = level;
            }
            self.first_card = Some(n.0.clone());
        } else if self.started_at.elapsed() < STARTUP_MERGE && self.first_card.is_none() && n.1 != "error" {
            self.first_card = Some(n.0.clone());
        }
        // same text again: refresh instead of stacking a duplicate card
        self.cards.retain(|(t, _, _)| *t != n.0);
        self.cards.push(n);
        if self.cards.len() > 4 {
            self.cards.remove(0);
        }
    }

    /// Drop the cards whose time is up.
    pub(in crate::app) fn expire(&mut self) {
        self.cards.retain(|(_, _, at)| at.elapsed() < NOTICE_LIFE);
    }

    /// Cards that couldn't be shown (a popup covers their rows) wait: their time restarts at `now`.
    pub(in crate::app) fn defer(&mut self, now: Instant) {
        for n in &mut self.cards {
            n.2 = now;
        }
    }

    pub(in crate::app) fn is_empty(&self) -> bool {
        self.cards.is_empty()
    }

    /// The cards, oldest first.
    pub(in crate::app) fn iter(&self) -> std::slice::Iter<'_, (String, String, Instant)> {
        self.cards.iter()
    }

    /// `text` is the first-run card's.
    pub(in crate::app) fn is_first_card(&self, text: &str) -> bool {
        self.first_card.as_deref() == Some(text)
    }

    pub(in crate::app) fn clear(&mut self) {
        self.cards.clear();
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
