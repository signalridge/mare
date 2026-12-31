//! View-only browser listener managed by the interactive TUI (`--web`, `webserver.enabled`, `/web`).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use mare_shared::ui::{WebControlAction, WebControlReply};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::app::{App, AppMsg};
use crate::rpc::RpcRuntime;
use crate::web::HostWebServer;

#[derive(Default)]
struct LiveWebSlot {
    epoch: u64,
    rpc: Option<Rc<RpcRuntime>>,
    server: Option<HostWebServer>,
}

#[derive(Default)]
pub(in crate::app) struct TuiWebState {
    slot: Rc<RefCell<LiveWebSlot>>,
    start_cancel: Option<CancellationToken>,
    start_task: Option<tokio::task::JoinHandle<()>>,
    stop_task: Option<tokio::task::JoinHandle<()>>,
    viewer_count: usize,
    notified_viewing: bool,
    boot_started: bool,
    busy_stopping: bool,
    cli_web: bool,
    cli_listen: Option<String>,
}

fn web_ui_installed(host: &mare_host::Host) -> bool {
    host.web.has_ui_path_mount() || host.web.has_root_mount() || host.web.has_ui_mount()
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

    pub(in crate::app) fn is_starting(&self) -> bool {
        self.start_task.is_some()
    }

    pub(in crate::app) fn status_reply(&self, host: &mare_host::Host) -> WebControlReply {
        WebControlReply {
            running: self.is_running(),
            url: self.url(),
            viewers: self.viewer_count,
            ui_installed: Some(web_ui_installed(host)),
            message: None,
            error: None,
        }
    }

    pub(in crate::app) async fn shutdown(&mut self) {
        if let Some(cancel) = self.start_cancel.take() {
            cancel.cancel();
        }
        {
            let mut slot = self.slot.borrow_mut();
            slot.epoch = slot.epoch.wrapping_add(1);
        }
        if let Some(prev) = self.stop_task.take() {
            let _ = prev.await;
        }
        if let Some(st) = self.start_task.take() {
            let _ = st.await;
        }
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
        drop(rpc);
        self.viewer_count = 0;
        self.notified_viewing = false;
        self.busy_stopping = false;
    }
}

pub(in crate::app) enum WebMsg {
    ViewersChanged(usize),
    Started { epoch: u64, result: Result<String, String>, reply: Option<oneshot::Sender<WebControlReply>> },
    StartCancelled { epoch: u64, reply: Option<oneshot::Sender<WebControlReply>> },
    Stopped { epoch: u64, was_running: bool, reply: Option<oneshot::Sender<WebControlReply>> },
}

impl App {
    pub(in crate::app) fn maybe_start_web_on_boot(&mut self) {
        if self.web.boot_started || self.web.is_running() || self.web.is_starting() || self.web.busy_stopping {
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
                let _ = reply.send(self.web.status_reply(&self.host));
            }
            WebControlAction::On => {
                if self.web.is_running() {
                    let mut r = self.web.status_reply(&self.host);
                    r.message = Some("already running".into());
                    let _ = reply.send(r);
                    return;
                }
                if self.web.is_starting() || self.web.busy_stopping {
                    let _ = reply.send(WebControlReply {
                        running: false,
                        url: None,
                        viewers: self.web.viewer_count,
                        ui_installed: Some(web_ui_installed(&self.host)),
                        message: None,
                        error: Some("web listener is starting or stopping".into()),
                    });
                    return;
                }
                self.spawn_start_web(Some(reply));
            }
            WebControlAction::Off => {
                if let Some(cancel) = self.web.start_cancel.take() {
                    cancel.cancel();
                }
                let stop_gen = {
                    let mut slot = self.web.slot.borrow_mut();
                    slot.epoch = slot.epoch.wrapping_add(1);
                    slot.epoch
                };
                let start_task = self.web.start_task.take();
                let prev_stop = self.web.stop_task.take();
                let (rpc, srv) = {
                    let mut slot = self.web.slot.borrow_mut();
                    (slot.rpc.take(), slot.server.take())
                };
                if start_task.is_none() && prev_stop.is_none() && srv.is_none() && rpc.is_none() {
                    let _ = reply.send(WebControlReply {
                        running: false,
                        url: None,
                        viewers: 0,
                        ui_installed: Some(web_ui_installed(&self.host)),
                        message: Some("already stopped".into()),
                        error: None,
                    });
                    return;
                }
                if let Some(rpc) = &rpc {
                    rpc.set_on_viewers_changed(None);
                }
                let was_running = srv.is_some() || start_task.is_some();
                self.web.viewer_count = 0;
                self.web.notified_viewing = false;
                self.web.busy_stopping = true;
                let tx = self.app_tx.clone();
                let slot = self.web.slot.clone();
                let handle = tokio::task::spawn_local(async move {
                    if let Some(prev) = prev_stop {
                        let _ = prev.await;
                    }
                    if let Some(st) = start_task {
                        let _ = st.await;
                    }
                    let (rpc2, srv2) = {
                        let mut guard = slot.borrow_mut();
                        (guard.rpc.take(), guard.server.take())
                    };
                    if let Some(r) = rpc2.as_ref() {
                        r.set_on_viewers_changed(None);
                    }
                    if let Some(mut srv) = srv {
                        srv.shutdown().await;
                    }
                    if let Some(mut srv2) = srv2 {
                        srv2.shutdown().await;
                    }
                    drop(rpc);
                    drop(rpc2);
                    let _ = tx.send(AppMsg::Web(WebMsg::Stopped { epoch: stop_gen, was_running, reply: Some(reply) }));
                });
                self.web.stop_task = Some(handle);
            }
        }
    }

    fn spawn_start_web(&mut self, reply: Option<oneshot::Sender<WebControlReply>>) {
        let my_gen = {
            let mut slot = self.web.slot.borrow_mut();
            slot.epoch = slot.epoch.wrapping_add(1);
            slot.epoch
        };
        let cancel = CancellationToken::new();
        self.web.start_cancel = Some(cancel.clone());
        let host: Arc<mare_host::Host> = self.host.clone();
        let cfg = host.config();
        let cli_listen = self.web.cli_listen.clone();
        let tx = self.app_tx.clone();
        let slot = self.web.slot.clone();
        let handle = tokio::task::spawn_local(async move {
            let rpc = RpcRuntime::from_host(&host).await;
            if cancel.is_cancelled() || slot.borrow().epoch != my_gen {
                drop(rpc);
                let _ = tx.send(AppMsg::Web(WebMsg::StartCancelled { epoch: my_gen, reply }));
                return;
            }
            let start_res = tokio::select! {
                res = crate::web::start_tui_webserver(&rpc, &cfg, cli_listen.as_deref()) => Some(res),
                _ = cancel.cancelled() => None,
            };
            let result = match start_res {
                Some(Ok(mut srv)) => {
                    if cancel.is_cancelled() || slot.borrow().epoch != my_gen {
                        srv.shutdown().await;
                        drop(rpc);
                        let _ = tx.send(AppMsg::Web(WebMsg::StartCancelled { epoch: my_gen, reply }));
                        return;
                    }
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
                Some(Err(msg)) => {
                    drop(rpc);
                    Err(msg)
                }
                None => {
                    drop(rpc);
                    let _ = tx.send(AppMsg::Web(WebMsg::StartCancelled { epoch: my_gen, reply }));
                    return;
                }
            };
            let _ = tx.send(AppMsg::Web(WebMsg::Started { epoch: my_gen, result, reply }));
        });
        self.web.start_task = Some(handle);
    }

    pub(in crate::app) fn handle_web_msg(&mut self, msg: WebMsg) {
        let tx = self.ui.i18n.bind(mare_shared::i18n::CORE_NS);
        let ui_ok = web_ui_installed(&self.host);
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
            WebMsg::StartCancelled { epoch, reply } => {
                if self.web.slot.borrow().epoch == epoch {
                    self.web.start_task = None;
                    self.web.start_cancel = None;
                }
                if let Some(reply) = reply {
                    let _ = reply.send(WebControlReply {
                        running: false,
                        url: None,
                        viewers: 0,
                        ui_installed: Some(ui_ok),
                        message: Some("stopped".into()),
                        error: None,
                    });
                }
            }
            WebMsg::Started { epoch, result, reply } => {
                if self.web.slot.borrow().epoch == epoch {
                    self.web.start_task = None;
                    self.web.start_cancel = None;
                } else {
                    if let Some(reply) = reply {
                        let _ = reply.send(WebControlReply {
                            running: false,
                            url: None,
                            viewers: 0,
                            ui_installed: Some(ui_ok),
                            message: Some("stopped".into()),
                            error: None,
                        });
                    }
                    return;
                }
                match result {
                    Ok(url) => {
                        self.web.viewer_count = 0;
                        self.web.notified_viewing = false;
                        if let Some(reply) = reply {
                            let _ = reply.send(WebControlReply {
                                running: true,
                                url: Some(url),
                                viewers: 0,
                                ui_installed: Some(ui_ok),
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
                                ui_installed: Some(ui_ok),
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
            WebMsg::Stopped { epoch, was_running, reply } => {
                if self.web.slot.borrow().epoch == epoch {
                    self.web.stop_task = None;
                    self.web.busy_stopping = false;
                }
                if let Some(reply) = reply {
                    let _ = reply.send(WebControlReply {
                        running: false,
                        url: None,
                        viewers: 0,
                        ui_installed: Some(ui_ok),
                        message: Some(if was_running { "stopped" } else { "already stopped" }.into()),
                        error: None,
                    });
                }
            }
        }
    }
}
