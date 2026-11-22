//! Which methods a connection may call: declared per-method in `mare_protocol::schema()` and
//! service contracts, defaulting to owner-only (`Primary`).

use super::*;

/// Public event types any peer may subscribe to via `events.subscribe` without listing
/// `events.subscribe` in `peer.allow`.
pub(super) const PEER_DEFAULT_EVENTS: &[&str] = &[proto::event_registry::EVENT_STATUS_CHANGED];
/// Protocol methods that hand work to the agent. The grant of the method is their authorization;
/// the turn that follows is the agent's own work (its tools go through the sandbox and
/// approvals), so it does not run in the peer's caller scope.
pub(super) const AGENT_WORK: &[&str] = &[
    "agent.prompt",
    "agent.steer",
    "agent.cancel",
    "agent.continue",
    "agent.update_queued",
    "agent.delete_queued",
    "compact.run",
];

pub(super) fn has_method(method: &str) -> bool {
    mare_protocol::protocol_methods().contains_key(method)
}

pub(super) fn protocol_methods() -> impl Iterator<Item = &'static str> {
    mare_protocol::protocol_methods().keys().map(String::as_str)
}

/// Privileged host-configuration, trust, credential, and execution operations withheld when
/// `webserver.remote_admin = false` on a non-loopback/trusted-host connection (SPEC §5.13).
const REMOTE_ADMIN_PROTOCOL_METHODS: &[&str] =
    &[methods::WORKSPACE_SET_TRUST, methods::OPTIONS_SET, methods::SERVICES_REGISTER];

/// Contract operations withheld when `webserver.remote_admin = false` (SPEC §5.13).
pub(super) fn withheld_for_non_admin_contract(service: &str, method: &str) -> bool {
    matches!(
        (service, method),
        ("llm", "login" | "logout" | "register_provider")
            | ("tools", "register")
            | ("hooks", "subscribe")
            | ("commands", "run" | "register")
            | (
                "ui",
                "send_editor"
                    | "update_editor"
                    | "call_keymap"
                    | "set_external_editor"
                    | "set_keymap"
                    | "delete_keymap",
            )
            | ("mcp", "connect" | "reconnect")
            | ("web", "register_fetch" | "register_search")
            | ("pkg" | "packages", "install" | "update" | "uninstall" | "remove")
            | ("fs", "write")
            | ("proc" | "process", "spawn")
            | ("terminal", "create")
            | ("cells" | "sandbox", "run" | "start")
            | ("subagent", "register_type")
            | ("webserver", "register_route" | "register_assets")
            | ("permissions" | "approvals", _)
    )
}

pub(super) fn is_remote_admin_protocol_method(method: &str) -> bool {
    REMOTE_ADMIN_PROTOCOL_METHODS.contains(&method)
}

pub(super) fn is_peer_default_method(method: &str) -> bool {
    mare_protocol::method_access(method) == mare_protocol::MethodAccess::PeerDefault
}

pub(super) fn peer_allow_in(cfg: &serde_json::Value) -> Vec<String> {
    cfg.get("peer")
        .and_then(|p| p.get("allow"))
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// The session's `peer.allow` list, read live from the effective config (a change applies to the
/// next call). Entries are exact operation names or `"events"` for the event stream (no prefix
/// wildcards, SPEC §5.8.1 / §5.11).
pub(super) fn peer_allow(host: &Host) -> Vec<String> {
    peer_allow_in(&host.kernel.config())
}

pub(super) fn events_stream_allowed_in(primary: bool, cfg: &serde_json::Value) -> bool {
    primary || peer_allow_in(cfg).iter().any(|entry| entry == "events" || entry == methods::EVENTS_SUBSCRIBE)
}

pub(super) fn events_stream_allowed(conn: &Conn, host: &Host) -> bool {
    events_stream_allowed_in(conn.is_owner(), &host.kernel.config())
}

pub(super) fn baseline_page_allowed_in(primary: bool, cfg: &serde_json::Value) -> bool {
    events_stream_allowed_in(primary, cfg)
        && (primary || peer_allow_in(cfg).iter().any(|entry| entry == "baseline.read"))
}

pub(super) fn baseline_page_access(conn: &Conn, host: &Host) -> Option<mare_kernel::BaselineAccess> {
    let primary = conn.is_owner();
    baseline_page_allowed_in(primary, &host.kernel.config())
        .then(|| Arc::new(move |config: &J| baseline_page_allowed_in(primary, config)) as mare_kernel::BaselineAccess)
}

/// Whether `include`/`exclude` strictly matches [`PEER_DEFAULT_EVENTS`] (`status/changed` only).
fn is_default_peer_events_filter(include: Option<&[String]>, exclude: &[String]) -> bool {
    include.is_some_and(|inc| {
        inc.len() == PEER_DEFAULT_EVENTS.len() && inc.iter().zip(PEER_DEFAULT_EVENTS).all(|(a, b)| a == b)
    }) && exclude.is_empty()
}

/// Enforce `events.subscribe` access and default-peer `status/changed` filter restriction in one place.
pub(super) fn check_events_subscribe(
    conn: &Conn,
    host: &Host,
    include: Option<&[String]>,
    exclude: &[String],
) -> Result<(), proto::RpcError> {
    let full = events_stream_allowed(conn, host);
    if full || is_default_peer_events_filter(include, exclude) {
        Ok(())
    } else {
        Err(proto::RpcError::coded("denied", "default peers may only subscribe explicitly to `status/changed`"))
    }
}

/// Whether event `name` may pass a connection's active event subscription filter (`events` grant or
/// default-peer `status/changed` subscription).
pub(super) fn event_allowed_in(primary: bool, cfg: &serde_json::Value, name: &str) -> bool {
    events_stream_allowed_in(primary, cfg) || PEER_DEFAULT_EVENTS.contains(&name)
}

impl Conn {
    /// May this connection call protocol method `method`? The primary connection may call any
    /// method; a peer's admission comes strictly from the method's contract declaration (default
    /// `Primary` = owner-only).
    pub(super) fn allowed(&self, method: &str) -> bool {
        let host = self.rpc.anchor_host().unwrap_or_else(|| self.host.clone());
        self.allowed_on(&host, method)
    }

    pub(super) fn allowed_on(&self, host: &Host, method: &str) -> bool {
        if self.is_owner() {
            return self.is_remote_admin_on(host) || !is_remote_admin_protocol_method(method);
        }
        match mare_protocol::method_access(method) {
            mare_protocol::MethodAccess::PeerDefault => true,
            mare_protocol::MethodAccess::Peer => self.granted_on(host, method),
            mare_protocol::MethodAccess::Primary => false,
        }
    }

    pub(super) fn granted_on(&self, host: &Host, name: &str) -> bool {
        self.is_owner() || peer_allow(host).iter().any(|entry| entry == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_admin_owner_cannot_register_subagent_types() {
        assert!(withheld_for_non_admin_contract("subagent", "register_type"));
        assert!(!withheld_for_non_admin_contract("subagent", "list_types"));
    }

    #[test]
    fn undeclared_and_omitted_protocol_methods_default_closed() {
        assert_eq!(mare_protocol::MethodAccess::from_schema_value(None), mare_protocol::MethodAccess::Primary);
        assert_eq!(
            mare_protocol::MethodAccess::from_schema_value(Some("unexpected")),
            mare_protocol::MethodAccess::Primary
        );
        assert_eq!(mare_protocol::method_access("nonexistent.method"), mare_protocol::MethodAccess::Primary);
    }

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
        }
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

    #[test]
    fn primary_only_methods_cannot_be_granted_by_schema() {
        for method in [methods::SERVICES_REGISTER, methods::OPTIONS_SET, methods::STATE_COMPARE_EXCHANGE] {
            assert_eq!(
                mare_protocol::method_access(method),
                mare_protocol::MethodAccess::Primary,
                "{method} must declare access = primary"
            );
            assert!(has_method(method), "{method} must be in protocol catalog");
        }
    }

    #[test]
    fn peer_allow_disallows_prefix_wildcards_for_events_stream() {
        assert!(!events_stream_allowed_in(false, &json!({ "peer": { "allow": ["*", "events*", "status*"] } })));
        assert!(events_stream_allowed_in(false, &json!({ "peer": { "allow": ["events"] } })));
        assert!(events_stream_allowed_in(false, &json!({ "peer": { "allow": ["events.subscribe"] } })));
    }

    /// Every protocol method root is either reserved (never a service name) or a built-in
    /// service whose contract owns the operation, so a grant names one thing.
    #[test]
    fn protocol_roots_are_reserved_or_owned_by_a_builtin_contract() {
        let lua = mlua::Lua::new();
        let contracts: mlua::Table = lua.load(mare_plugin::service_contracts_lua().as_ref()).eval().unwrap();
        for method in protocol_methods() {
            let root = method.split('.').next().unwrap();
            assert!(
                mare_kernel::contracts::PROTOCOL_ROOTS.contains(&root) || contracts.contains_key(root).unwrap(),
                "protocol root `{root}` ({method}) is neither reserved nor a built-in service"
            );
        }
    }
}
