//! The trust prompt overlay.

use crate::app::*;

/// After the first frame: `trust/resolve` plugins and the configured default settle the trust
/// decision ([`Host::settle_trust`]); when nothing does and the default is to ask, the overlay.
pub(in crate::app) async fn settle_and_ask_trust(host: &std::sync::Arc<Host>) -> Result<()> {
    if host.settle_trust().await? {
        ask_trust(host).await?;
    }
    Ok(())
}

/// The trust overlay (SPEC §3.3 part four, after Codex `tui/src/onboarding/trust_directory.rs`):
/// a normal select (so the same keys, hint bar and test harness apply) shown over the live first
/// frame; the answer goes to [`Host::answer_trust`], which loads the project's resources on
/// "Trust and load". Esc means "Not now".
async fn ask_trust(host: &std::sync::Arc<Host>) -> Result<()> {
    use mare_host::TrustChoice;
    let rr = mare_shared::project::resource_root(&host.cwd);
    let subject = mare_shared::project::trust_subject(&rr);
    let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_default();
    // the same `~` + middle-elision rule as the welcome line and the status bar
    let shown = mare_shared::style::display_path(&subject.display().to_string(), &home, 56);
    let mut body = vec![shown];
    if subject != rr.start.as_path() {
        let start_shown = mare_shared::style::display_path(&rr.start.display().to_string(), &home, 56);
        body.push(format!("started in {start_shown}"));
    }
    body.push(String::new());
    let resources = mare_config::trust::summarize(&host.cwd);
    if resources.is_empty() {
        // a git repository without project resources (Codex onboarding): the question is about
        // the permission preset sessions here start with
        body.push(
            "Untrusted folders start each session read-only: edits and commands ask first. \
             Trusting applies from the next session."
                .to_string(),
        );
    } else {
        body.push("This folder contains project resources:".to_string());
        for (cat, n) in resources {
            let cat = match (n, cat) {
                (1, "plugins") => "plugin",
                (1, "skills") => "skill",
                (1, "prompt templates") => "prompt template",
                (1, "system prompt files") => "system prompt file",
                (_, c) => c,
            };
            body.push(format!("  • {n} {cat}"));
        }
        body.push(String::new());
        body.push("mare works without trusting it; these resources just don't load.".to_string());
    }
    let item = |label: &str, detail: &str| SelectItem {
        label: label.into(),
        detail: Some(detail.into()),
        ..Default::default()
    };
    let items = vec![
        item("Trust and load", "remember for this folder"),
        item("Don't trust", "remember; never load them"),
        item("Not now", "don't load them this time; ask again next time"),
    ];
    let (tx, rx) = tokio::sync::oneshot::channel();
    let sent = host.ui.send(mare_shared::ui::UiCmd::Select {
        title: "Trust this folder?".into(),
        title_right: vec![],
        split: Default::default(),
        items,
        selected: 0,
        filter: String::new(),
        tabs: vec![],
        tab: 0,
        kind: "list".into(),
        keys: vec![],
        body,
        vim: false,
        highlight: None,
        reply: tx,
        token: 0,
        modal_id: 0,
    });
    let choice = match if sent {
        rx.await.unwrap_or(Err(mare_shared::ui::Dismissed::Cancelled))
    } else {
        Err(mare_shared::ui::Dismissed::Cancelled)
    } {
        Ok(r) if r.index == 0 => TrustChoice::Trust,
        Ok(r) if r.index == 1 => TrustChoice::DontTrust,
        _ => TrustChoice::NotNow,
    };
    host.answer_trust(choice).await
}
