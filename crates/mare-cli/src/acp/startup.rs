//! The checks a session host passes before `session/new`, `fork`, `load` or `resume` answers.

use std::sync::Arc;

use mare_host::Host;
use mlua::{MultiValue, Value};
use serde_json::{Value as J, json};

use super::AcpErr;
use crate::rpc::call_service;

/// The startup checks every ACP session host passes before the client gets its id: config
/// errors and warnings, headless trust settling, (for a host opened from `resumed`'s file)
/// the session plugin's resume error, and last the login gate. The caller disposes of the host on
/// error.
pub(super) async fn check_started_host(
    host: &Arc<Host>,
    strict_config: bool,
    resumed: Option<&str>,
) -> Result<(), AcpErr> {
    if host.flags().get("env").is_some() || host.flags().get("env-cwd").is_some() {
        return Err(AcpErr::InvalidParams(
            "--env cannot be used with mare acp: ACP sessions run in the editor's environment".to_string(),
        )
        .with_projector(host));
    }
    if strict_config {
        if let Some(msg) = crate::strict_startup_error(host).await {
            return Err(AcpErr::InvalidParams(msg).with_projector(host));
        }
    } else {
        if let Err(msg) = crate::report_config_warnings(host, false).await {
            return Err(AcpErr::InvalidParams(msg).with_projector(host));
        }
        if let Some(msg) = host.config_error() {
            return Err(AcpErr::Internal(msg).with_projector(host));
        }
        crate::report_plugin_warnings(host);
    }
    if let Err(e) = crate::settle_headless_trust(host).await {
        return Err(AcpErr::Internal(format!("{e:#}")).with_projector(host));
    }
    if strict_config && let Some(msg) = crate::strict_startup_error(host).await {
        return Err(AcpErr::InvalidParams(msg).with_projector(host));
    }
    if let Some(session_id) = resumed
        && let Some((err, code)) = crate::headless::resume_error_details(host).await
    {
        let err = if code.as_deref() == Some("busy") {
            AcpErr::SessionBusy { session_id: session_id.to_string(), reason: "locked", message: err }
        } else {
            AcpErr::InvalidParams(err)
        };
        return Err(err.with_projector(host));
    }
    require_ready(host).await
}

/// A session that a login is needed for does not open: the editor gets `auth_required` here
/// instead of on the first prompt. Any other reason for not being ready, and a host whose `llm`
/// service gives no answer, open the session; the prompt reports it.
pub(super) async fn require_ready(host: &Host) -> Result<(), AcpErr> {
    let mut refusal = login_refusal(host).await;
    // A keyless endpoint (ollama, lmstudio) offers its models only once its list has been read,
    // which app/ready has only started: with no model yet, wait for the lists and ask again.
    if refusal.is_some() && matches!(call_service(host, "llm", "current", vec![]).await, Ok(J::Null)) {
        let opts = json!({ "configured": true, "min_age_ms": 0, "timeout_ms": 5000 });
        let _ = call_service(host, "llm", "refresh_catalog", vec![opts]).await;
        refusal = login_refusal(host).await;
    }
    match refusal {
        Some(reason) => Err(AcpErr::AuthRequired(reason).with_projector(host)),
        None => Ok(()),
    }
}

/// Why `llm.ready` refuses, when logging in would fix it.
async fn login_refusal(host: &Host) -> Option<String> {
    let mut values = host.call_service("llm", "ready", MultiValue::new()).await.ok()?.into_iter();
    match (values.next(), values.next(), values.next()) {
        (Some(Value::Boolean(false)), Some(Value::String(reason)), Some(Value::String(kind)))
            if kind.as_bytes() == b"auth" =>
        {
            Some(reason.to_string_lossy())
        }
        _ => None,
    }
}
