//! The ACP error type: what a failed request answers with, and which session's output projectors
//! scope the message.

use mare_host::{Host, SessionError};
use mare_shared::wire_projection::WireProjector;

use super::wire;

pub(super) enum AcpErr {
    InvalidParams(String),
    /// A session-scoped request names a session that does not exist or is not active: ACP's
    /// `-32002` Resource not found, with the session id (and why) in `data`.
    SessionNotFound {
        session_id: String,
        message: String,
    },
    /// A session restore (`session/resume` or `session/load`) targets an occupied session
    /// (already active in this process, or locked by another writer process): keeps `-32602`
    /// Invalid params while attaching structured machine-readable busy data alongside the
    /// human-readable message.
    SessionBusy {
        session_id: String,
        reason: &'static str,
        message: String,
    },
    /// Logging in to a model provider would fix the failure: ACP's `-32000` Authentication
    /// required, with why and how in `data`.
    AuthRequired(String),
    Internal(String),
    Scoped(Box<Self>, Vec<WireProjector>),
}

/// The error for a request whose session the manager cannot hand out: one that is not loaded
/// (never existed, or closed) is not found; one still closing is a conflict with this request.
pub(super) fn session_lookup_error(err: SessionError, session: &str) -> AcpErr {
    match err {
        SessionError::NotLoaded(_) => {
            AcpErr::SessionNotFound { session_id: session.to_string(), message: format!("unknown session `{session}`") }
        }
        SessionError::Closing(_) => AcpErr::InvalidParams(format!("session is already closing: {session}")),
        other => AcpErr::InvalidParams(other.to_string()),
    }
}

impl AcpErr {
    pub(super) fn into_rpc(self) -> agent_client_protocol::Error {
        match self {
            Self::InvalidParams(msg) => agent_client_protocol::Error::invalid_params().data(msg),
            Self::SessionNotFound { session_id, message } => agent_client_protocol::Error::from(
                agent_client_protocol::ErrorCode::from(agent_client_protocol::v1::schema::ErrorCode::ResourceNotFound),
            )
            .data(serde_json::json!({ "sessionId": session_id, "message": message })),
            Self::SessionBusy { session_id, reason, message } => {
                agent_client_protocol::Error::invalid_params().data(serde_json::json!({
                    "code": "session_busy",
                    "reason": reason,
                    "busy": true,
                    "sessionId": session_id,
                    "message": message,
                }))
            }
            Self::AuthRequired(msg) => agent_client_protocol::Error::auth_required().data(msg),
            Self::Internal(msg) => agent_client_protocol::Error::internal_error().data(msg),
            Self::Scoped(error, projectors) => wire::project_error(error.into_rpc(), &projectors),
        }
    }

    pub(super) fn with_projector(self, host: &Host) -> Self {
        self.with_hook(mare_shared::wire_projection::hook(host.lua()))
    }

    pub(super) fn with_hook(self, projector: Option<WireProjector>) -> Self {
        self.with_hooks(projector.into_iter().collect())
    }

    pub(super) fn with_hooks(self, projectors: Vec<WireProjector>) -> Self {
        if projectors.is_empty() {
            return self;
        }
        match self {
            Self::Scoped(error, mut existing) => {
                existing.extend(projectors);
                Self::Scoped(error, existing)
            }
            error => Self::Scoped(Box::new(error), projectors),
        }
    }
}
