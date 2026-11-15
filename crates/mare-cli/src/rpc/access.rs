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
    methods::PEER_IDLE_SUBSCRIBE,
    methods::PEER_IDLE_UNSUBSCRIBE,
    methods::SHUTDOWN,
];

/// Protocol methods that hand work to the agent. The grant of the method is their authorization;
/// the turn that follows is the agent's own work (its tools go through the sandbox and
/// approvals), so it does not run in the peer's caller scope.
pub(super) const AGENT_WORK: &[&str] =
    &[methods::PROMPT, methods::PROMPT_TRY, methods::STEER, methods::FOLLOW_UP, methods::ABORT, methods::COMPACT];

/// Protocol methods never granted to a peer: a slash command can do anything the user can
/// (SPEC 5.8.1 part six, D16), and `session.transition` / `session.record` are `access = "primary"`
/// in SPEC §5.8.1, so running them is the primary's.
const PRIMARY_ONLY: &[&str] = &[methods::COMMAND_RUN, methods::SESSION_TRANSITION, methods::SESSION_RECORD];

/// Every method this server implements (advertised to the primary frontend).
pub(super) const ALL_METHODS: &[&str] = &[
    methods::OUTPUT_BACKENDS,
    methods::OUTPUT_SPILL,
    methods::OUTPUT_SPILL_BYTES,
    methods::OUTPUT_READ_BYTES,
    methods::OUTPUT_READ,
    methods::OUTPUT_RELEASE,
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
    methods::COMMANDS_REGISTER,
    methods::COMMANDS_LIST,
    methods::COMMANDS_UNREGISTER,
    methods::PROVIDERS_REGISTER,
    methods::PROVIDERS_UNREGISTER,
    methods::MARKDOWN_PRESENT,
    methods::MARKDOWN_SNAPSHOT,
    methods::MARKDOWN_CANCEL,
    methods::MARKDOWN_RELEASE,
    methods::MARKDOWN_PRESENTERS,
    methods::SESSION_NEW,
    methods::SESSION_RESUME,
    methods::SESSION_FORK,
    methods::SESSION_LIST,
    methods::QUERY_CALL,
    methods::QUERY_PROVIDERS,
    methods::SESSION_SEARCH_SESSIONS,
    methods::SESSION_SEARCH_EVENTS,
    methods::SESSION_READ_EVENT,
    methods::SESSION_TRACE_SESSION,
    methods::SESSION_TRACE_EVENT,
    methods::SESSION_TRANSITION,
    methods::SESSION_RENAME,
    methods::SESSION_LABEL,
    methods::SESSION_ARCHIVE,
    methods::SESSION_UNARCHIVE,
    methods::SESSION_DELETE,
    methods::SESSION_REWIND,
    methods::PROMPT,
    methods::PROMPT_TRY,
    methods::STEER,
    methods::FOLLOW_UP,
    methods::ABORT,
    methods::OPTIONS_GET,
    methods::OPTIONS_SET,
    methods::CONFIG_DESCRIBE,
    methods::COMMAND_RUN,
    methods::STATE_GET,
    methods::STATE_SNAPSHOT,
    methods::STATE_COMPARE_EXCHANGE,
    methods::COMPACT,
    methods::SHUTDOWN,
    methods::EVENTS_SUBSCRIBE,
    methods::SANDBOX_RUN,
    methods::SANDBOX_START,
    methods::SANDBOX_WAIT,
    methods::SANDBOX_RESET,
    methods::SANDBOX_STATUS,
    methods::SANDBOX_LIST,
    methods::SANDBOX_CATALOG,
    methods::SANDBOX_CANCEL,
    methods::TOOLS_REGISTER,
    methods::TOOLS_UNREGISTER,
    methods::HOOKS_SUBSCRIBE,
    methods::HOOKS_UNSUBSCRIBE,
    methods::SESSION_MESSAGES,
    methods::SESSION_ENTRIES,
    methods::SESSION_RECORD,
    methods::SESSION_RECORDS,
    methods::MODELS_LIST,
    methods::MCP_SERVERS,
    methods::MCP_LIST,
    methods::MCP_CONNECT,
    methods::MCP_RECONNECT,
    methods::MCP_RESOURCES,
    methods::MCP_READ,
    methods::MCP_PROMPTS,
    methods::MCP_GET,
    methods::PACKAGES_STATUS,
    methods::PACKAGES_INSTALL,
    methods::PACKAGES_UPDATE,
    methods::PACKAGES_REMOVE,
    methods::PACKAGES_DIRS,
    methods::FLAGS_LIST,
    methods::FLAGS_GET,
    methods::WEB_PROVIDERS,
    methods::WEB_SEARCH,
    methods::WEB_FETCH,
    methods::WEB_SELECTION,
    methods::WEB_REGISTER,
    methods::WEB_UNREGISTER,
    methods::MESSAGE_REGISTER_TYPE,
    methods::MESSAGE_APPEND,
    methods::MESSAGE_TYPES,
    methods::ENTRY_RENDERER,
    methods::MARKDOWN_REGISTER_TRANSFORM,
    methods::MARKDOWN_TRANSFORM,
    methods::PEER_INFO,
    methods::STATUS_GET,
    methods::PEER_MESSAGE,
    methods::PEER_NOTIFY_WHEN_IDLE,
    methods::REALTIME_START,
    methods::REALTIME_APPEND,
    methods::REALTIME_STOP,
    methods::FS_READ,
    methods::FS_WRITE,
    methods::FS_LIST,
    methods::FS_STAT,
    methods::FS_WATCH,
    methods::FS_UNWATCH,
    methods::PROCESS_SPAWN,
    methods::PROCESS_WRITE,
    methods::PROCESS_KILL,
    methods::PROCESS_RESIZE,
    methods::AGENT_SPAWN,
    methods::AGENT_LIST,
    methods::AGENT_GET,
    methods::AGENT_WAIT,
    methods::AGENT_STEER,
    methods::AGENT_CANCEL,
    methods::JOBS_LIST,
    methods::JOBS_READ,
    methods::JOBS_BACKGROUND,
    methods::JOBS_KILL,
    methods::PEER_IDLE_SUBSCRIBE,
    methods::PEER_IDLE_UNSUBSCRIBE,
    methods::UI_SELECT_HIGHLIGHT,
    methods::TERMINAL_OPEN,
    methods::TERMINAL_SEND,
    methods::TERMINAL_READ,
    methods::TERMINAL_SIGNAL,
    methods::TERMINAL_RESIZE,
    methods::TERMINAL_CLOSE,
    methods::TERMINAL_LIST,
];

/// The session's `peer.allow` list, read live from the effective config (a change applies to the
/// next call). Entries are method names, `prefix*`, or `"events"` for the event stream.
pub(super) fn peer_allow(host: &Host) -> Vec<String> {
    host.kernel
        .config()
        .get("peer")
        .and_then(|p| p.get("allow"))
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// Option root keys that control authorization, credentials, plugins, or process execution.
/// Only the primary (owner/host) connection may mutate these via `options.set`; a peer socket
/// with `"options.set"` in `peer.allow` must not escalate its own privileges (e.g. `peer.allow`).
const OWNER_ONLY_OPTIONS: &[&str] = &[
    "agents",
    "approval_constraints",
    "approval_policy",
    "builtins",
    "editor",
    "lua_memory_mb",
    "packages",
    "peer",
    "permission",
    "permissions",
    "pkg",
    "plugins",
    "policy_timeout_ms",
    "providers",
    "public_events",
    "tool_commands",
    "tools_disabled",
    "tools_enabled",
    "trust_default",
    "watchdog_ms",
];

/// Whether `key` (or its top-level root before `.`) may only be mutated by the primary connection.
pub(super) fn is_owner_only_option(key: &str) -> bool {
    let root = key.split('.').next().unwrap_or(key);
    OWNER_ONLY_OPTIONS.contains(&root)
}

impl Conn {
    /// May this connection call protocol method `method`? The primary frontend may call
    /// everything; a peer the protocol defaults plus what the session grants.
    pub(super) fn allowed(&self, method: &str) -> bool {
        self.primary || PEER_DEFAULT.contains(&method) || (!PRIMARY_ONLY.contains(&method) && self.granted(method))
    }

    /// Has the session granted `name` to this connection (`peer.allow`)? Only this decides
    /// a peer's access to a contract operation: protocol defaults never grant a service.
    pub(super) fn granted(&self, name: &str) -> bool {
        self.primary
            || peer_allow(&self.host).iter().any(|pat| match pat.strip_suffix('*') {
                Some(prefix) => name.starts_with(prefix),
                None => pat == name,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_methods_are_advertised_for_primary_and_excluded_from_peer_default() {
        for m in [
            methods::SESSION_SEARCH_SESSIONS,
            methods::SESSION_SEARCH_EVENTS,
            methods::SESSION_READ_EVENT,
            methods::SESSION_TRACE_SESSION,
            methods::SESSION_TRACE_EVENT,
        ] {
            assert!(ALL_METHODS.contains(&m), "{m} missing from ALL_METHODS");
            assert!(!PEER_DEFAULT.contains(&m), "{m} must not be in PEER_DEFAULT");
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
    fn session_transition_and_record_are_primary_only() {
        for method in [methods::SESSION_TRANSITION, methods::SESSION_RECORD] {
            assert!(PRIMARY_ONLY.contains(&method), "{method} must be PRIMARY_ONLY");
            assert!(!PEER_DEFAULT.contains(&method), "{method} must not be PEER_DEFAULT");
            assert!(ALL_METHODS.contains(&method), "{method} must be in ALL_METHODS");
        }
    }

    #[test]
    fn owner_only_options_cover_auth_and_dotted_keys() {
        for k in [
            "peer",
            "peer.allow",
            "permission",
            "permissions",
            "approval_policy",
            "providers",
            "providers.openai.api_key",
            "packages",
            "pkg",
            "plugins",
            "plugins.permissions.preset",
            "trust_default",
        ] {
            assert!(is_owner_only_option(k), "{k} must be owner-only");
        }
        for k in ["effort", "model", "reduce_motion", "theme", "flavor"] {
            assert!(!is_owner_only_option(k), "{k} should not be owner-only");
        }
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
