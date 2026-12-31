//! The startup gate: ready, blocked, recovered; the command-line prompt.

use crate::app::*;

/// The startup gate's state (written only here).
pub(in crate::app) struct StartupGate {
    /// Trust and `app/ready` haven't finished yet: no prompt is sent (
    /// `handleStartupSubmit`: the text stays in the input box).
    pub(in crate::app) starting: bool,
    /// the command-line prompt (`mare "…"`), sent once startup is ready; put back into the
    /// input box when startup is blocked
    pub(in crate::app) prompt: Option<String>,
    pub(in crate::app) error: Option<String>,
    /// the releases of the listeners waiting for what lifts a startup block
    /// ([`watch_startup_recovery`])
    pub(in crate::app) watch: Vec<mlua::Function>,
}

pub(in crate::app) async fn complete_startup(
    host: Arc<Host>,
    tx: mpsc::UnboundedSender<AppMsg>,
    yield_after_ready: bool,
    strict_config: bool,
) {
    host.restore_startup_gc();
    if let Err(error) = settle_and_ask_trust(&host).await {
        if strict_config {
            let message = crate::strict_startup_error(&host).await.unwrap_or_else(|| format!("{error:#}"));
            let _ = tx.send(AppMsg::StartupStrictError(message));
            return;
        }
        let message = format!("{error:#}");
        crate::detach::fail_background_startup(&message);
        let _ = tx.send(AppMsg::StartupFailed(message, StartupFailure::Trust));
        return;
    }
    host.emit_app_ready().await;
    if strict_config && let Some(message) = crate::strict_startup_error(&host).await {
        let _ = tx.send(AppMsg::StartupStrictError(message));
        return;
    }
    if let Some(error) = crate::headless::resume_error(&host).await {
        crate::detach::fail_background_startup(&error);
        let _ = tx.send(AppMsg::StartupFailed(error, StartupFailure::Resume));
        return;
    }
    crate::detach::mark_startup_ready();
    let _ = tx.send(AppMsg::StartupReady);
    if yield_after_ready {
        tokio::task::yield_now().await;
    }
    // ui/ready once the first frame is drawn (a startup block that lifts later sends it then)
    finish_startup(&host).await;
}

impl StartupGate {
    /// Startup in progress: nothing failed, no prompt held, nothing watched.
    pub(in crate::app) fn new() -> Self {
        Self { starting: true, prompt: None, error: None, watch: vec![] }
    }
}

/// Listen for what lifts a startup block (see [`StartupFailure`]): sends
/// [`AppMsg::StartupRecovered`]. Returns the listeners' releases (called once recovered).
fn watch_startup_recovery(
    host: &Arc<Host>,
    tx: mpsc::UnboundedSender<AppMsg>,
    kind: StartupFailure,
) -> mlua::Result<Vec<mlua::Function>> {
    // listeners of the host's fiber
    let (ctx, owner) = (host.kernel.host_ctx()?, host.kernel.host_owner()?);
    let events: &[&str] = match kind {
        StartupFailure::Resume => &["session/new", "session/loaded"],
        StartupFailure::Trust => &["reload/completed"],
    };
    let mut ids = vec![];
    for &event in events {
        let tx = tx.clone();
        let reload = event == "reload/completed";
        let f = mare_shared::lua::reg::internal_sync_fn(host.lua(), move |_, args: mlua::MultiValue| {
            // a reload with notices (a package, plugin or hook failed) leaves the block in place
            let clean = !reload
                || match args.into_iter().next() {
                    Some(mlua::Value::Table(t)) => {
                        t.get::<Option<mlua::Table>>("notices").ok().flatten().is_none_or(|n| n.raw_len() == 0)
                    }
                    _ => true,
                };
            if clean {
                let _ = tx.send(AppMsg::StartupRecovered);
            }
            Ok(())
        })?;
        // it only posts to the app's loop, which handles it after this dispatch: no order needed
        ids.push(host.kernel.host_on(&ctx, owner, event, f, mare_kernel::HostOn::default())?);
    }
    Ok(ids)
}

/// Slash commands that need nothing from trust, session loading, or `app/ready`, so they run
/// immediately even while startup is still in progress.
fn is_startup_exempt_command(text: &str) -> bool {
    matches!(text.trim().strip_prefix('/'), Some("quit" | "exit" | "q" | "detach"))
}

impl App {
    /// While startup is in progress or blocked, Enter sends nothing and keeps nothing for later
    /// like every refused prompt,
    /// "not sent: <reason>" in the transcript (a card while startup still sets the transcript
    /// up) and the text back in the input box ([`crate::not_sent`]). A blocked startup never
    /// traps the input: slash commands (/new, /resume, /reload, /quit, …) still run. While
    /// startup is still in progress, `/quit`, `/exit`, `/q`, and `/detach` still run immediately
    /// because they need nothing from trust, session loading, or `app/ready`. True when `text`
    /// was refused.
    pub(in crate::app) fn refused_during_startup(&mut self, text: &str) -> bool {
        let reason = match &self.startup.error {
            Some(_) if text.trim_start().starts_with('/') => return false,
            Some(error) => format!("startup is blocked: {error} — /new, /resume or /reload can fix it"),
            None if self.startup.starting && is_startup_exempt_command(text) => return false,
            None if self.startup.starting => "startup is still in progress — press Enter once it's ready".into(),
            None => return false,
        };
        crate::not_sent::restore(&mut self.ed(), text);
        self.sync_editor_state();
        if self.startup.starting {
            // the transcript is still being set up (a resumed session replaces it): a card
            let msg = self.ui.i18n.bind(mare_shared::i18n::CORE_NS).trf("not sent: {reason}", &[("reason", &reason)]);
            self.push_notice((msg, "warning".into(), Instant::now()));
        } else {
            let node = crate::not_sent::notice(&self.ui.theme.read().unwrap(), &reason);
            self.handle_cmd(UiCmd::Print { node });
        }
        true
    }

    fn dispatch_startup_prompt(&mut self, prompt: String) {
        self.record_submitted_history(&prompt);
        self.dispatch(prompt, Vec::new(), Vec::new());
    }

    /// The command-line prompt: sent once startup is ready, in the input box when it's blocked.
    pub(in crate::app) fn startup_prompt(&mut self, prompt: String) {
        if self.startup.starting || self.startup.error.is_some() {
            self.startup.prompt = Some(prompt);
        } else {
            self.dispatch_startup_prompt(prompt);
        }
    }

    /// Startup is ready: prompts may be sent (the command-line prompt goes now).
    pub(in crate::app) fn startup_ready(&mut self) {
        self.startup.starting = false;
        if let Some(prompt) = self.startup.prompt.take() {
            self.dispatch_startup_prompt(prompt);
        }
    }

    /// Record a post-`app/ready` `--strict-config` failure and request a clean exit.
    pub(in crate::app) fn startup_strict_error(&mut self, message: String) {
        self.startup_strict_error = Some(message);
        self.quit = true;
    }

    /// Startup failed: prompts are refused (slash commands still run) until what failed is
    /// fixed; the command-line prompt goes into the input box instead of being sent.
    pub(in crate::app) fn startup_failed(&mut self, error: String, kind: StartupFailure) {
        self.startup.starting = false;
        self.startup.error = Some(error.clone());
        if let Some(prompt) = self.startup.prompt.take()
            && self.ed().text().trim().is_empty()
        {
            self.ed().set_text(&prompt);
            self.sync_editor_state();
        }
        self.push_notice((startup_blocked_notice(&self.ui.i18n, &error), "error".into(), Instant::now()));
        if self.startup.watch.is_empty() {
            match watch_startup_recovery(&self.host, self.app_tx.clone(), kind) {
                Ok(ids) => self.startup.watch = ids,
                Err(e) => tracing::warn!("startup recovery: {e}"),
            }
        }
    }

    /// The startup block lifted: prompts may be sent again; nothing is sent on its own.
    pub(in crate::app) fn startup_recovered(&mut self) {
        for release in self.startup.watch.drain(..) {
            if let Err(e) = release.call::<()>(()) {
                tracing::warn!("startup recovery: {e}");
            }
        }
        // the startup task stopped at the failure, before ui/ready (only it reports one): that is
        // sent now, once, so what waits for it (onboarding, the model catalogue refresh) still runs
        if self.startup.error.take().is_some() {
            let msg = self.ui.i18n.bind(mare_shared::i18n::CORE_NS).tr("Startup unblocked").into_owned();
            self.push_notice((msg, "info".into(), Instant::now()));
            let h = self.host.clone();
            tokio::task::spawn_local(async move { finish_startup(&h).await });
        }
    }
}

/// The end of startup once trust and session restoration are settled: `ui/ready`. The startup
/// task sends it, or lifting a startup block does when a failure stopped the task before it.
pub(in crate::app) async fn finish_startup(h: &mare_host::Host) {
    mare_shared::profile::mark("ui/ready");
    h.emit_json("ui/ready", serde_json::json!({})).await;
}

/// The notice while startup is blocked: what failed and what lifts it (nothing is held).
fn startup_blocked_notice(i18n: &mare_shared::i18n::Store, error: &str) -> String {
    i18n.bind(mare_shared::i18n::CORE_NS).trf(
        "Startup blocked: {error} — /new, /resume or /reload can fix it; prompts are not sent until then",
        &[("error", error)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn startup_cli_prompt_is_recorded_in_editor_history_for_immediate_and_deferred_dispatch() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let tmp = tempfile::tempdir().unwrap();
                let opts = mare_host::HostOptions {
                    cwd: tmp.path().to_path_buf(),
                    mode: mare_shared::ui::Mode::Tui,
                    config: serde_json::json!({}),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: true,
                };
                let ui = UiShared::new();
                let host = mare_host::Host::with_ui(opts, ui.clone()).await.unwrap();
                let (app_tx, _app_rx) = tokio::sync::mpsc::unbounded_channel();
                let mut app = App::new(host.clone(), ui, app_tx, 80, 24);
                app.history =
                    crate::app::input::prompt_history::PromptHistory::load_from(tmp.path().join("history.jsonl"));

                // Deferred startup dispatch: prompt arrives while `starting == true`, then `startup_ready()`.
                app.startup_prompt("deferred cli prompt".into());
                app.startup_ready();
                app.handle_key(KeyEvent::new(KeyCode::Up, Modifiers::NONE));
                assert_eq!(
                    app.ed().raw_text(),
                    "deferred cli prompt",
                    "Up after an accepted deferred initial CLI prompt must recall it from editor history"
                );

                // Immediate startup dispatch: prompt arrives after `starting == false`.
                app.ed().clear();
                app.history.reset();
                app.startup_prompt("immediate cli prompt".into());
                app.handle_key(KeyEvent::new(KeyCode::Up, Modifiers::NONE));
                assert_eq!(
                    app.ed().raw_text(),
                    "immediate cli prompt",
                    "Up after an accepted immediate initial CLI prompt must recall it from editor history"
                );

                host.shutdown().await;
            })
            .await;
    }

    #[tokio::test]
    async fn quit_and_detach_bypass_startup_gate_while_other_input_waits() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let tmp = tempfile::tempdir().unwrap();
                let opts = mare_host::HostOptions {
                    cwd: tmp.path().to_path_buf(),
                    mode: mare_shared::ui::Mode::Tui,
                    config: serde_json::json!({}),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({ "no_session": true }),
                    no_user_plugins: true,
                };
                let ui = UiShared::new();
                let host = mare_host::Host::with_ui(opts, ui.clone()).await.unwrap();
                let (app_tx, _app_rx) = tokio::sync::mpsc::unbounded_channel();
                let mut app = App::new(host.clone(), ui, app_tx, 80, 24);
                assert!(app.startup.starting);

                for cmd in ["/quit", "/exit", "/q", "/detach", "  /quit  "] {
                    assert!(!app.refused_during_startup(cmd), "{cmd:?} must be accepted while startup is in progress");
                }
                for refused in ["hello", "/model", "/quit extra", "/detach now"] {
                    assert!(
                        app.refused_during_startup(refused),
                        "{refused:?} must stay refused while startup is in progress"
                    );
                }

                host.shutdown().await;
            })
            .await;
    }
}
