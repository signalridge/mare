//! The checks a session host passes before `session/new`, `fork`, `load` or `resume` answers.

use std::sync::Arc;

use mare_host::Host;
use mlua::{MultiValue, Value};

use super::AcpErr;

/// The startup checks every ACP session host passes before the client gets its id: config
/// errors and warnings, headless trust settling, (for a host opened from `resumed`'s file)
/// the session plugin's resume error, and last the login gate. The caller disposes of the host on
/// error.
pub(super) async fn check_started_host(
    host: &Arc<Host>,
    strict_config: bool,
    resumed: Option<&str>,
) -> Result<(), AcpErr> {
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
async fn require_ready(host: &Host) -> Result<(), AcpErr> {
    let Ok(values) = host.call_service("llm", "ready", MultiValue::new()).await else {
        return Ok(());
    };
    let mut values = values.into_iter();
    let (ready, reason, kind) = (values.next(), values.next(), values.next());
    match (ready, reason, kind) {
        (Some(Value::Boolean(false)), Some(Value::String(reason)), Some(Value::String(kind)))
            if kind.as_bytes() == b"auth" =>
        {
            Err(AcpErr::AuthRequired(reason.to_string_lossy()).with_projector(host))
        }
        _ => Ok(()),
    }
}
