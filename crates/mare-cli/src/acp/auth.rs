//! ACP `initialize` `authMethods`: advertise one terminal login method (`mare acp --login`) when
//! the client declares `auth.terminal` or the legacy `_meta["terminal-auth"]` capability.

use agent_client_protocol::v1::schema::{AuthMethod, AuthMethodTerminal, ClientCapabilities, Meta};
use serde_json::{Map, Value, json};

const METHOD_ID: &str = "mare-login";
const METHOD_NAME: &str = "Log in with mare";
const METHOD_DESCRIPTION: &str = "Sign in to a model provider in a terminal";
const TERMINAL_AUTH_META: &str = "terminal-auth";

pub(super) fn methods(caps: &ClientCapabilities) -> Vec<AuthMethod> {
    let standard = caps.auth.terminal;
    let legacy = caps.meta.as_ref().and_then(|meta| meta.get(TERMINAL_AUTH_META)) == Some(&Value::Bool(true));
    if !standard && !legacy {
        return Vec::new();
    }
    let mut method =
        AuthMethodTerminal::new(METHOD_ID, METHOD_NAME).description(METHOD_DESCRIPTION).args(vec!["--login".into()]);
    if legacy
        && let Ok(exe) = std::env::current_exe()
        && let Some(command) = exe.to_str()
    {
        let mut env = Map::new();
        if let Ok(home) = std::env::var("MARE_HOME")
            && !home.is_empty()
        {
            env.insert("MARE_HOME".into(), Value::String(home));
        }
        let legacy_entry = json!({
            "type": "terminal",
            "label": METHOD_NAME,
            "command": command,
            "args": ["login"],
            "env": env,
        });
        method = method.meta(Meta::from_iter([(TERMINAL_AUTH_META.to_owned(), legacy_entry)]));
    }
    vec![AuthMethod::Terminal(method)]
}
