//! [`Conn`] mare → host callbacks: issuing tagged callback requests and cancelling pending ones.

use super::*;

impl Conn {
    pub(super) fn cancel_ui_pending_for_session(&self, session_id: &str, reason: &str) {
        let err = proto::RpcError::core(proto::ErrorCode::Internal, reason);
        for m in UI_PROMPT_METHODS {
            self.cancel_pending_filtered(Some(m), Some(session_id), err.clone());
        }
    }

    pub(super) fn cancel_answerer_pending_for_session(&self, session_id: &str, reason: &str) {
        let err = proto::RpcError::core(proto::ErrorCode::Internal, reason);
        for m in
            [methods::APPROVAL_REQUEST, methods::MCP_ELICITATION].into_iter().chain(UI_PROMPT_METHODS.iter().copied())
        {
            self.cancel_pending_filtered(Some(m), Some(session_id), err.clone());
        }
    }

    /// Cancel pending callbacks matching a method, refusing their results and notifying the host.
    pub(super) fn cancel_pending(&self, method: Option<&str>, reason: &str) {
        self.cancel_pending_with(method, proto::RpcError::core(proto::ErrorCode::Internal, reason));
    }

    /// Cancel pending callbacks matching a method on a specific session, leaving other sessions intact.
    pub(super) fn cancel_pending_for_session(&self, method: Option<&str>, session_id: &str, reason: &str) {
        self.cancel_pending_filtered(
            method,
            Some(session_id),
            proto::RpcError::core(proto::ErrorCode::Internal, reason),
        );
    }

    pub(super) fn cancel_pending_with(&self, method: Option<&str>, error: proto::RpcError) {
        self.cancel_pending_filtered(method, None, error);
    }

    fn cancel_pending_filtered(&self, method: Option<&str>, session_id: Option<&str>, error: proto::RpcError) {
        let pending = {
            let mut map = self.pending.borrow_mut();
            let ids: Vec<_> = map
                .iter()
                .filter(|(_, p)| {
                    method.is_none_or(|m| p.method == m)
                        && session_id.is_none_or(|sid| p.session_id.as_deref() == Some(sid))
                })
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter().filter_map(|id| map.remove(&id).map(|p| (id, p))).collect::<Vec<_>>()
        };
        for (id, p) in pending {
            if !self.closed.get() {
                self.notify(methods::CANCEL_REQUEST, json!({ "id": id }));
            }
            let _ = p.reply.send(Err(error.clone()));
        }
    }

    /// Human approval has no default timeout; disconnect and cancellation still end the wait.
    pub(super) async fn call_with_timeout_for_session(
        &self,
        method: &str,
        session_id: &str,
        params: J,
        timeout: Option<Duration>,
    ) -> Option<J> {
        self.call_result_tagged(method, Some(session_id.to_owned()), None, params, timeout).await.ok()
    }

    pub(super) async fn call_result_with_updates(
        &self,
        method: &str,
        params: J,
        timeout: Option<Duration>,
        update_tx: Option<mpsc::Sender<J>>,
    ) -> Result<J, mare_kernel::ServiceCallError> {
        let session_id = params.get("session_id").and_then(J::as_str).map(str::to_owned);
        self.call_result_tagged(method, session_id, update_tx, params, timeout).await
    }

    pub(super) async fn call_result_tagged(
        &self,
        method: &str,
        session_id: Option<String>,
        update_tx: Option<mpsc::Sender<J>>,
        params: J,
        timeout: Option<Duration>,
    ) -> Result<J, mare_kernel::ServiceCallError> {
        if method == methods::CALLBACK_CALL {
            let arg = params.get("arguments").unwrap_or(&params);
            for proj in self.active_projectors() {
                proj.check_json_keys(arg).map_err(mare_kernel::ServiceCallError::Arguments)?;
            }
        }
        if self.closed.get() {
            return Err(mare_kernel::ServiceCallError::CallbackDisconnected);
        }
        let n = self.next_id.get();
        self.next_id.set(n + 1);
        let id = format!("mare-{n}");
        let (tx, rx) = oneshot::channel();
        self.pending.borrow_mut().insert(
            id.clone(),
            PendingRequest { method: method.into(), session_id, params: params.clone(), update_tx, reply: tx },
        );
        let _guard = PendingGuard { conn: self, id: id.clone() };
        self.send(&Message::request(RequestId::String(id), method, params));
        if self.closed.get() {
            return Err(mare_kernel::ServiceCallError::CallbackDisconnected);
        }
        let waited = wait_callback(rx, timeout);
        #[cfg(test)]
        let waited = wait_probe::observe(method, waited);
        match waited.await {
            Some(Ok(Ok(v))) => Ok(v),
            Some(Ok(Err(error))) => {
                if self.closed.get() {
                    Err(mare_kernel::ServiceCallError::CallbackDisconnected)
                } else if let Some(code) = error.error_code().map(str::to_owned) {
                    // a coded error from the remote implementation: checked against the
                    // contract like any provider error (a code it does not declare is `internal`)
                    let data = error.data().and_then(|data| data.get("data")).cloned();
                    Err(mare_kernel::ServiceCallError::Coded(mare_kernel::ErrorValue {
                        code,
                        message: mare_shared::errors::bounded(error.message()),
                        data,
                    }))
                } else {
                    // no structured code: an unexpected failure of the remote implementation,
                    // bounded and logged like any other `internal`
                    Err(mare_kernel::internal_error(&format!("remote implementation of {method}"), error.message()))
                }
            }
            Some(Err(_)) => Err(mare_kernel::ServiceCallError::CallbackDisconnected),
            None => Err(mare_kernel::ServiceCallError::CallbackTimeout),
        }
    }
}
