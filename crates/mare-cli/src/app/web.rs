//! View-only browser listener managed by the interactive TUI (`--web`, `webserver.enabled`, `/web`).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use mare_shared::ui::{WebControlAction, WebControlReply};
use tokio::sync::oneshot;

use crate::app::{App, AppMsg};
use crate::rpc::RpcRuntime;
use crate::web::HostWebServer;

#[derive(Default)]
struct LiveWebSlot {
    rpc: Option<Rc<RpcRuntime>>,
    server: Option<HostWebServer>,
}

#[derive(Default)]
pub(in crate::app) struct TuiWebState {
    slot: Rc<RefCell<LiveWebSlot>>,
    viewer_count: usize,
    notified_viewing: bool,
    boot_started: bool,
    busy: bool,
    cli_web: bool,
    cli_listen: Option<String>,
}

impl TuiWebState {
    pub(in crate::app) fn configure_from_args(&mut self, args: &serde_json::Value) {
        self.cli_web = args.get("web").and_then(|v| v.as_bool()) == Some(true);
        self.cli_listen = args.get("web_listen").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_owned);
    }

    pub(in crate::app) fn viewer_count(&self) -> usize {
        self.viewer_count
    }

    pub(in crate::app) fn url(&self) -> Option<String> {
        self.slot.borrow().server.as_ref().map(|s| s.url().to_owned())
    }

    pub(in crate::app) fn is_running(&self) -> bool {
        self.slot.borrow().server.is_some()
    }

    pub(in crate::app) fn status_reply(&self) -> WebControlReply {
        WebControlReply {
            running: self.is_running(),
            url: self.url(),
            viewers: self.viewer_count,
            message: None,
            error: None,
        }
    }

    pub(in crate::app) async fn shutdown(&mut self) {
        let (rpc, srv) = {
            let mut slot = self.slot.borrow_mut();
            (slot.rpc.take(), slot.server.take())
        };
        if let Some(rpc) = &rpc {
            rpc.set_on_viewers_changed(None);
        }
        if let Some(mut srv) = srv {
            srv.shutdown().await;
        }
        self.viewer_count = 0;
        self.notified_viewing = false;
        self.busy = false;
    }
}

pub(in crate::app) enum WebMsg {
    ViewersChanged(usize),
    Started { result: Result<String, String>, reply: Option<oneshot::Sender<WebControlReply>> },
    Stopped { was_running: bool, reply: Option<oneshot::Sender<WebControlReply>> },
}

impl App {
    pub(in crate::app) fn maybe_start_web_on_boot(&mut self) {
        if self.web.boot_started || self.web.is_running() || self.web.busy {
            return;
        }
        self.web.boot_started = true;
        let cfg = self.host.config();
        if !crate::web::should_start_webserver(&cfg, self.web.cli_web, self.web.cli_listen.as_deref()) {
            return;
        }
        self.spawn_start_web(None);
    }

    pub(in crate::app) fn handle_web_control(
        &mut self,
        action: WebControlAction,
        reply: oneshot::Sender<WebControlReply>,
    ) {
        match action {
            WebControlAction::Status => {
                let _ = reply.send(self.web.status_reply());
            }
            WebControlAction::On => {
                if self.web.is_running() {
                    let mut r = self.web.status_reply();
                    r.message = Some("already running".into());
                    let _ = reply.send(r);
                    return;
                }
                if self.web.busy {
                    let _ = reply.send(WebControlReply {
                        running: false,
                        url: None,
                        viewers: self.web.viewer_count,
                        message: None,
                        error: Some("web listener is starting or stopping".into()),
                    });
                    return;
                }
                self.spawn_start_web(Some(reply));
            }
            WebControlAction::Off => {
                if !self.web.is_running() && !self.web.busy {
                    let _ = reply.send(WebControlReply {
                        running: false,
                        url: None,
                        viewers: 0,
                        message: Some("already stopped".into()),
                        error: None,
                    });
                    return;
                }
                let (rpc, srv) = {
                    let mut slot = self.web.slot.borrow_mut();
                    (slot.rpc.take(), slot.server.take())
                };
                let was_running = srv.is_some();
                if let Some(rpc) = &rpc {
                    rpc.set_on_viewers_changed(None);
                }
                self.web.viewer_count = 0;
                self.web.notified_viewing = false;
                self.web.busy = true;
                let tx = self.app_tx.clone();
                tokio::task::spawn_local(async move {
                    if let Some(mut srv) = srv {
                        srv.shutdown().await;
                    }
                    drop(rpc);
                    let _ = tx.send(AppMsg::Web(WebMsg::Stopped { was_running, reply: Some(reply) }));
                });
            }
        }
    }

    fn spawn_start_web(&mut self, reply: Option<oneshot::Sender<WebControlReply>>) {
        self.web.busy = true;
        let host: Arc<mare_host::Host> = self.host.clone();
        let cfg = host.config();
        let cli_listen = self.web.cli_listen.clone();
        let tx = self.app_tx.clone();
        let slot = self.web.slot.clone();
        tokio::task::spawn_local(async move {
            let rpc = RpcRuntime::from_host(&host).await;
            let result = match crate::web::start_tui_webserver(&rpc, &cfg, cli_listen.as_deref()).await {
                Ok(srv) => {
                    let url = srv.url().to_owned();
                    let vtx = tx.clone();
                    rpc.set_on_viewers_changed(Some(Box::new(move |count| {
                        let _ = vtx.send(AppMsg::Web(WebMsg::ViewersChanged(count)));
                    })));
                    let mut guard = slot.borrow_mut();
                    guard.rpc = Some(rpc);
                    guard.server = Some(srv);
                    Ok(url)
                }
                Err(msg) => {
                    drop(rpc);
                    Err(msg)
                }
            };
            let _ = tx.send(AppMsg::Web(WebMsg::Started { result, reply }));
        });
    }

    pub(in crate::app) fn handle_web_msg(&mut self, msg: WebMsg) {
        let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
        match msg {
            WebMsg::ViewersChanged(count) => {
                let prev = self.web.viewer_count;
                self.web.viewer_count = count;
                if count == 0 {
                    self.web.notified_viewing = false;
                } else if prev == 0 && !self.web.notified_viewing {
                    self.web.notified_viewing = true;
                    let note = tx.tr("Browser viewer connected (view-only)").into_owned();
                    self.push_notice_with_id((note, "info".into(), Instant::now()), Some("web-viewer".into()));
                }
            }
            WebMsg::Started { result, reply } => {
                self.web.busy = false;
                match result {
                    Ok(url) => {
                        self.web.viewer_count = 0;
                        self.web.notified_viewing = false;
                        if let Some(reply) = reply {
                            let _ = reply.send(WebControlReply {
                                running: true,
                                url: Some(url),
                                viewers: 0,
                                message: None,
                                error: None,
                            });
                        } else {
                            let note = tx.trf(
                                "Web viewer listening on {url} (run `mare web url` for login link)",
                                &[("url", &url)],
                            );
                            self.push_notice_with_id((note, "info".into(), Instant::now()), Some("web-status".into()));
                        }
                    }
                    Err(err) => {
                        if let Some(reply) = reply {
                            let _ = reply.send(WebControlReply {
                                running: false,
                                url: None,
                                viewers: 0,
                                message: None,
                                error: Some(err),
                            });
                        } else {
                            let note = tx.trf("Web viewer failed to start: {err}", &[("err", &err)]);
                            self.push_notice_with_id(
                                (note, "warning".into(), Instant::now()),
                                Some("web-status".into()),
                            );
                        }
                    }
                }
            }
            WebMsg::Stopped { was_running, reply } => {
                self.web.busy = false;
                if let Some(reply) = reply {
                    let _ = reply.send(WebControlReply {
                        running: false,
                        url: None,
                        viewers: 0,
                        message: Some(if was_running { "stopped" } else { "already stopped" }.into()),
                        error: None,
                    });
                }
            }
        }
    }
}
