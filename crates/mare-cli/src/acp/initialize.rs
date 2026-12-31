//! ACP `initialize`: agree on the protocol version, note whether the client renders compaction
//! updates, and advertise what this server implements.

#[path = "auth.rs"]
mod auth;

use std::sync::atomic::{AtomicBool, Ordering};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, Implementation, InitializeRequest, InitializeResponse, McpCapabilities, PromptCapabilities,
    SessionAdditionalDirectoriesCapabilities, SessionCapabilities, SessionCloseCapabilities, SessionDeleteCapabilities,
    SessionForkCapabilities, SessionListCapabilities, SessionResumeCapabilities,
};

/// The `initialize` response; records the client's `session.compaction` capability.
pub(super) fn response(init: &InitializeRequest, client_compaction: &AtomicBool) -> InitializeResponse {
    let supports_compaction = init.client_capabilities.session.as_ref().and_then(|s| s.compaction.as_ref()).is_some();
    client_compaction.store(supports_compaction, Ordering::Relaxed);
    let caps = AgentCapabilities::new()
        .load_session(true)
        .mcp_capabilities(McpCapabilities::new().http(true))
        .prompt_capabilities(PromptCapabilities::new().image(true).audio(true).embedded_context(true))
        .session_capabilities(
            SessionCapabilities::new()
                .list(SessionListCapabilities::new())
                .resume(SessionResumeCapabilities::new())
                .close(SessionCloseCapabilities::new())
                .delete(SessionDeleteCapabilities::new())
                .fork(SessionForkCapabilities::new())
                .additional_directories(SessionAdditionalDirectoriesCapabilities::new()),
        );
    InitializeResponse::new(init.protocol_version.min(ProtocolVersion::LATEST))
        .agent_info(Implementation::new("mare", env!("CARGO_PKG_VERSION")))
        .agent_capabilities(caps)
        .auth_methods(auth::methods(&init.client_capabilities))
}
