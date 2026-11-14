//! Which methods a connection may call: the peer default, the full list, `peer.allow`.

use super::*;

/// Methods a peer (socket) connection may call without the session allowing more (SPEC §5.11):
/// identity, read-only status, the inbound message entry point and the idle notification.
/// `shutdown` only ends the connection itself.
const PEER_DEFAULT: &[&str] = &[
    methods::INITIALIZE,
    methods::PEER_INFO,
    methods::STATUS_GET,
    methods::PEER_MESSAGE,
    methods::PEER_NOTIFY_WHEN_IDLE,
    methods::SHUTDOWN,
];

/// Every method this server implements (advertised to the primary frontend).
pub(super) const ALL_METHODS: &[&str] = &[
    methods::INITIALIZE,
    methods::SESSION_NEW,
    methods::SESSION_RESUME,
    methods::SESSION_FORK,
    methods::SESSION_LIST,
    methods::PROMPT,
    methods::STEER,
    methods::FOLLOW_UP,
    methods::ABORT,
    methods::THEME_LIST,
    methods::THEME_GET,
    methods::THEME_INSPECT,
    methods::THEME_SELECT,
    methods::THEME_PREVIEW,
    methods::THEME_CANCEL_PREVIEW,
    methods::THEME_REGISTER,
    methods::THEME_UNREGISTER,
    methods::THEME_OVERRIDE,
    methods::THEME_RESET,
    methods::OPTIONS_GET,
    methods::OPTIONS_SET,
    methods::COMMAND_RUN,
    methods::STATE_GET,
    methods::COMPACT,
    methods::SHUTDOWN,
    methods::EVENTS_SUBSCRIBE,
    methods::TOOLS_REGISTER,
    methods::HOOKS_SUBSCRIBE,
    methods::SESSION_MESSAGES,
    methods::SESSION_ENTRIES,
    methods::MODELS_LIST,
    methods::PEER_INFO,
    methods::STATUS_GET,
    methods::PEER_MESSAGE,
    methods::PEER_NOTIFY_WHEN_IDLE,
];

/// The session's `peer.allow` list, read live from the effective config (a change applies to the
/// next call). Entries are method names, `prefix*`, or `"events"` for the event stream.
fn peer_allow(host: &Host) -> Vec<String> {
    host.kernel
        .config()
        .get("peer")
        .and_then(|p| p.get("allow"))
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

impl Conn {
    /// May this connection call `method`? The primary frontend may call everything.
    pub(super) fn allowed(&self, method: &str) -> bool {
        if self.primary || PEER_DEFAULT.contains(&method) {
            return true;
        }
        peer_allow(&self.host).iter().any(|pat| match pat.strip_suffix('*') {
            Some(prefix) => method.starts_with(prefix),
            None => pat == method,
        })
    }

    /// Event notifications (`event`) are part of the full RPC, not the peer default: a peer gets
    /// only `status/changed` unless the session allows `"events"` (or `events.subscribe`).
    pub(super) fn gets_events(&self) -> bool {
        self.primary || self.allowed("events") || self.allowed(methods::EVENTS_SUBSCRIBE)
    }
}
