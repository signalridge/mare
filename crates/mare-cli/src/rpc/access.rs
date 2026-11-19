//! Which methods a connection may call: the peer default, the full list, `peer.allow`.

use super::*;

/// Methods a peer (socket) connection may call without the session allowing more (SPEC §5.11):
/// identity, the inbound message entry point and the idle notification.
/// `shutdown` only ends the connection itself.
const PEER_DEFAULT: &[&str] = &[
    methods::INITIALIZE,
    methods::PEER_INFO,
    methods::PEER_MESSAGE,
    methods::PEER_NOTIFY_WHEN_IDLE,
    methods::PEER_IDLE_SUBSCRIBE,
    methods::PEER_IDLE_UNSUBSCRIBE,
    methods::SHUTDOWN,
];

/// Contract operations open to any peer without listing them in `peer.allow` (SPEC §5.11):
/// read-only unified status (`status.get`).
pub(super) const PEER_DEFAULT_OPERATIONS: &[&str] = &["status.get"];

/// Protocol methods that hand work to the agent. The grant of the method is their authorization;
/// the turn that follows is the agent's own work (its tools go through the sandbox and
/// approvals), so it does not run in the peer's caller scope.
pub(super) const AGENT_WORK: &[&str] =
    &[methods::PROMPT, methods::PROMPT_TRY, methods::STEER, methods::FOLLOW_UP, methods::ABORT, methods::COMPACT];

const PRIMARY_ONLY: &[&str] = &[];

/// Every method this server implements (advertised to the primary frontend).
pub(super) const ALL_METHODS: &[&str] = &[
    methods::PEER_CLIENT_LIST,
    methods::PEER_CLIENT_CONNECT,
    methods::PEER_CLIENT_INFO,
    methods::PEER_CLIENT_STATUS,
    methods::PEER_CLIENT_SEND,
    methods::PEER_CLIENT_WAIT_MESSAGE,
    methods::PEER_CLIENT_WAIT_IDLE,
    methods::PEER_CLIENT_CLOSE,
    methods::INITIALIZE,
    methods::SERVICES_LIST,
    methods::SERVICES_CALL,
    methods::SERVICES_REGISTER,
    methods::SERVICES_UNREGISTER,
    methods::REGISTRATIONS_RELEASE,
    methods::PROVIDERS_REGISTER,
    methods::PROVIDERS_UNREGISTER,
    methods::PROMPT,
    methods::PROMPT_TRY,
    methods::STEER,
    methods::FOLLOW_UP,
    methods::ABORT,
    methods::OPTIONS_GET,
    methods::OPTIONS_SET,
    methods::CONFIG_DESCRIBE,
    methods::STATE_GET,
    methods::STATE_SNAPSHOT,
    methods::STATE_COMPARE_EXCHANGE,
    methods::COMPACT,
    methods::SHUTDOWN,
    methods::EVENTS_LIST,
    methods::EVENTS_SUBSCRIBE,
    methods::TOOLS_REGISTER,
    methods::TOOLS_UNREGISTER,
    methods::MODELS_LIST,
    methods::FLAGS_LIST,
    methods::FLAGS_GET,
    methods::PEER_INFO,
    methods::PEER_MESSAGE,
    methods::PEER_NOTIFY_WHEN_IDLE,
    methods::FS_WATCH,
    methods::FS_UNWATCH,
    methods::PEER_IDLE_SUBSCRIBE,
    methods::PEER_IDLE_UNSUBSCRIBE,
    methods::UI_SELECT_HIGHLIGHT,
];

pub(super) fn peer_allow_in(cfg: &serde_json::Value) -> Vec<String> {
    cfg.get("peer")
        .and_then(|p| p.get("allow"))
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// The session's `peer.allow` list, read live from the effective config (a change applies to the
/// next call). Entries are method names, `prefix*`, or `"events"` for the event stream.
pub(super) fn peer_allow(host: &Host) -> Vec<String> {
    peer_allow_in(&host.kernel.config())
}

pub(super) fn matches_pattern(pat: &str, candidate: &str) -> bool {
    match pat.strip_suffix('*') {
        Some(prefix) => candidate.starts_with(prefix),
        None => pat == candidate,
    }
}

pub(super) fn events_stream_allowed_in(primary: bool, cfg: &serde_json::Value) -> bool {
    primary
        || peer_allow_in(cfg)
            .iter()
            .any(|pat| matches_pattern(pat, "events") || matches_pattern(pat, methods::EVENTS_SUBSCRIBE))
}

pub(super) fn events_stream_allowed(conn: &Conn) -> bool {
    events_stream_allowed_in(conn.is_owner(), &conn.host.kernel.config())
}

impl Conn {
    /// May this connection call protocol method `method`? The primary frontend may call
    /// everything; a peer the protocol defaults plus what the session grants.
    pub(super) fn allowed(&self, method: &str) -> bool {
        self.is_owner() || PEER_DEFAULT.contains(&method) || (!PRIMARY_ONLY.contains(&method) && self.granted(method))
    }

    /// Has the session granted `name` to this connection (`peer.allow`)? Only this decides
    /// a peer's access to a contract operation: protocol defaults never grant a service.
    pub(super) fn granted(&self, name: &str) -> bool {
        self.is_owner() || peer_allow(&self.host).iter().any(|pat| matches_pattern(pat, name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_methods_are_advertised_for_primary_and_excluded_from_peer_default() {
        let lua = mlua::Lua::new();
        let contracts: mlua::Table = lua.load(mare_plugin::service_contracts_lua().as_ref()).eval().unwrap();
        let session: mlua::Table = contracts.get("session").unwrap();
        let methods_tbl: mlua::Table = session.get("methods").unwrap();
        for name in ["search", "search_items", "get_item", "trace", "trace_item"] {
            let spec: mlua::Table = methods_tbl.get(name).unwrap();
            assert_eq!(spec.get::<String>("expose").unwrap(), "both", "{name}");
            assert_eq!(spec.get::<Option<String>>("access").unwrap().as_deref(), None, "{name} must default primary");
            let op = format!("session.{name}");
            assert!(!PEER_DEFAULT_OPERATIONS.contains(&op.as_str()), "{op} must not be PEER_DEFAULT_OPERATIONS");
        }
    }

    #[test]
    fn all_methods_matches_protocol_schema_catalog() {
        use std::collections::BTreeSet;

        let all_set: BTreeSet<&str> = ALL_METHODS.iter().copied().collect();
        assert_eq!(all_set.len(), ALL_METHODS.len(), "ALL_METHODS contains duplicate entries");

        for &m in PEER_DEFAULT {
            assert!(all_set.contains(m), "PEER_DEFAULT method {m} missing from ALL_METHODS");
        }

        let catalog = mare_protocol::schema();
        let schema_methods: BTreeSet<&str> = catalog["methods"]
            .as_object()
            .expect("schema.methods must be an object")
            .keys()
            .map(String::as_str)
            .collect();

        let missing_from_schema: Vec<&str> = all_set.difference(&schema_methods).copied().collect();
        let missing_from_all: Vec<&str> = schema_methods.difference(&all_set).copied().collect();
        assert!(
            missing_from_schema.is_empty() && missing_from_all.is_empty(),
            "ALL_METHODS and mare_protocol::schema().methods drifted: missing_from_schema={missing_from_schema:?}, missing_from_all={missing_from_all:?}"
        );
    }

    #[test]
    fn session_add_record_is_primary_only_and_transition_is_lua_only() {
        let lua = mlua::Lua::new();
        let contracts: mlua::Table = lua.load(mare_plugin::service_contracts_lua().as_ref()).eval().unwrap();
        let session: mlua::Table = contracts.get("session").unwrap();
        let methods: mlua::Table = session.get("methods").unwrap();

        let add_record: mlua::Table = methods.get("add_record").unwrap();
        let add_access: Option<String> = add_record.get("access").unwrap();
        assert_ne!(add_access.as_deref(), Some("peer"), "session.add_record must stay primary-only");
        assert_eq!(add_record.get::<Option<String>>("expose").unwrap().as_deref(), Some("both"));

        let transition: mlua::Table = methods.get("transition").unwrap();
        let tr_expose: Option<String> = transition.get("expose").unwrap();
        assert!(matches!(tr_expose.as_deref(), None | Some("lua")), "session.transition must stay expose=lua");
    }

    /// Every protocol method root is either reserved (never a service name) or a built-in
    /// service whose contract owns the operation, so a grant names one thing.
    #[test]
    fn protocol_roots_are_reserved_or_owned_by_a_builtin_contract() {
        let lua = mlua::Lua::new();
        let contracts: mlua::Table = lua.load(mare_plugin::service_contracts_lua().as_ref()).eval().unwrap();
        for method in ALL_METHODS {
            let root = method.split('.').next().unwrap();
            assert!(
                mare_kernel::contracts::PROTOCOL_ROOTS.contains(&root) || contracts.contains_key(root).unwrap(),
                "protocol root `{root}` ({method}) is neither reserved nor a built-in service"
            );
        }
    }
}
