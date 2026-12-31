//! Default-deny read-only policy for view-only browser clients (`Principal::Viewer`).
//!
//! Existing `access` metadata (`primary` / `peer` / `peer_default`) mixes reads and writes
//! (for example `agent.prompt` and `session.delete` are `access = "peer"`, and `peer.message`
//! is `access = "peer_default"`). Viewers on a TUI-mode host are strictly limited to observing
//! the session, events, and read-only metadata; everything else is refused server-side.
//! Service-contract methods opt in declaratively via `viewer_read = true` in the contract manifest.

use mare_protocol::methods;

/// Protocol-layer methods a view-only browser client may call.
/// `ui.attach` is further constrained in `ui_bridge.rs` so responder/approvals are refused.
pub(super) fn is_viewer_protocol_allowed(method: &str) -> bool {
    matches!(
        method,
        methods::INITIALIZE
            | methods::SHUTDOWN
            | methods::CONNECTION_SET_CAPABILITIES
            | methods::PEER_INFO
            | methods::EVENTS_LIST
            | methods::EVENTS_SUBSCRIBE
            | methods::BASELINE_READ
            | methods::CONFIG_DESCRIBE
            | methods::FLAGS_LIST
            | methods::FLAGS_GET
            | methods::OPTIONS_GET
            | methods::SERVICES_LIST
            | methods::STATE_SNAPSHOT
            | methods::UI_ATTACH
            | methods::UI_DETACH
    )
}
