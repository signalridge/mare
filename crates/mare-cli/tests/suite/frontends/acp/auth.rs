//! `auth_required` (-32000): when an editor is told to log in, and when it is not.

use super::*;
use std::io::Write;

const AUTH_REQUIRED: i64 = -32000;

/// A `MARE_HOME` declaring an openai-compat provider `compat` keyed by `FIXTURE_KEY` with no model
/// listing, at a closed localhost port (a request that goes out fails to connect), and a workspace.
struct Compat {
    home: tempfile::TempDir,
    ws: tempfile::TempDir,
}

impl Compat {
    /// `default_model` is the configured model; with `None` the provider also offers no model.
    fn new(default_model: Option<&str>) -> Self {
        let home = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let (model, models) = match default_model {
            Some(model) => {
                (format!("model = '{model}',"), "{ { model_id = 'chat', context_window = 128000, max_output = 8192 } }")
            }
            None => (String::new(), "{}"),
        };
        Self::configured(
            home,
            &format!(
                "mare.setup {{ {model} plugins = {{ llm = {{ retry_base_ms = 1 }} }}, providers = {{ compat = {{
                   wire = 'openai-chat', base_url = 'http://127.0.0.1:{port}/v1', api_key_env = 'FIXTURE_KEY',
                   list_models = false, models = {models} }} }} }}"
            ),
        )
    }

    /// A `MARE_HOME` with `init` as its config, and a workspace.
    fn configured(home: tempfile::TempDir, init: &str) -> Self {
        std::fs::create_dir_all(home.path().join("config")).unwrap();
        std::fs::write(home.path().join("config/init.lua"), init).unwrap();
        Self { home, ws: tempfile::tempdir().unwrap() }
    }

    /// No configured model and no key anywhere: only the built-in keyless providers, `ollama` at
    /// `ollama_url` and `lmstudio` at a closed port.
    fn keyless(ollama_url: &str) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        Self::configured(
            tempfile::tempdir().unwrap(),
            &format!(
                "mare.setup {{ providers = {{ ollama = {{ base_url = '{ollama_url}' }},
                   lmstudio = {{ base_url = 'http://127.0.0.1:{port}/v1' }} }} }}"
            ),
        )
    }

    fn cmd(&self, args: &[&str]) -> std::process::Command {
        let mut cmd = mare_cmd();
        cmd.args(args).current_dir(self.ws.path()).env("MARE_HOME", self.home.path()).env_remove("FIXTURE_KEY");
        // a provider key from the developer's shell would count as logged in
        for (name, _) in std::env::vars_os() {
            if name.to_str().is_some_and(|n| n.ends_with("_API_KEY")) {
                cmd.env_remove(name);
            }
        }
        cmd
    }

    /// Start an initialized `mare acp`, with `FIXTURE_KEY` set when `key` is given.
    fn serve(&self, args: &[&str], key: Option<&str>) -> RpcClient {
        let mut cmd = self.cmd(args);
        cmd.arg("acp");
        if let Some(key) = key {
            cmd.env("FIXTURE_KEY", key);
        }
        cmd.stderr(Stdio::piped());
        let mut rpc = RpcClient::spawn_cmd(&mut cmd);
        let _ = call(&mut rpc, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
        rpc
    }

    fn open(&self, rpc: &mut RpcClient) -> Value {
        call(rpc, "session/new", json!({ "cwd": self.ws.path(), "mcpServers": [] }))
    }

    /// `mare <args>` to completion, `stdin` piped in.
    fn run(&self, args: &[&str], stdin: &str) {
        let mut cmd = self.cmd(args);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = ChildGroup::spawn(&mut cmd).unwrap();
        child.0.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
        let out = wait_output_timeout(child, DEFAULT_CMD_TIMEOUT);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

fn call(rpc: &mut RpcClient, method: &str, params: Value) -> Value {
    rpc.call_raw(method, params, |_| json!(null))
}

fn prompt(rpc: &mut RpcClient, opened: &Value) -> Value {
    let sid = opened["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{opened}"));
    call(rpc, "session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "hi" }] }))
}

fn assert_asks_to_log_in(response: &Value) {
    assert_eq!(response["error"]["code"], AUTH_REQUIRED, "{response}");
    let how = response["error"]["data"].as_str().unwrap_or_default();
    assert!(how.contains("mare login compat") && how.contains("FIXTURE_KEY"), "says how to log in: {response}");
}

/// A session whose model has no credentials does not open, by any of the four requests that open
/// one. Kimi packages/acp-server/test/removed-model.test.ts:181-204 ("still asks the user to sign
/// in").
#[test]
fn acp_session_open_without_credentials_is_auth_required() {
    let compat = Compat::new(Some("compat/chat"));
    // a saved session with a completed turn (forking needs one), made with another model
    let mut rpc = acp_in_home(compat.home.path(), json!([{ "text": "hello" }]), &[], &[]);
    let _ = call(&mut rpc, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    let opened = compat.open(&mut rpc);
    let answered = prompt(&mut rpc, &opened);
    assert_eq!(answered["result"]["stopReason"], "end_turn", "{answered}");
    let sid = opened["result"]["sessionId"].clone();
    rpc.kill_and_wait();

    // the server's `--model` choice applies to the sessions it restores
    let mut rpc = compat.serve(&["--model", "compat/chat"], None);
    assert_asks_to_log_in(&compat.open(&mut rpc));
    for method in ["session/resume", "session/load", "session/fork"] {
        let restored = call(&mut rpc, method, json!({ "sessionId": sid, "cwd": compat.ws.path(), "mcpServers": [] }));
        assert_asks_to_log_in(&restored);
    }
    rpc.kill_and_wait();
}

/// No model while a provider is logged in is not something a login fixes: the session opens and
/// the prompt says to choose a model. Kimi
/// packages/acp-server/test/removed-model.test.ts:160 ("asks the user to choose one, not to sign
/// in").
#[test]
fn acp_session_without_a_model_but_logged_in_opens() {
    let compat = Compat::new(None);
    let mut rpc = compat.serve(&[], Some("test-key"));
    let opened = compat.open(&mut rpc);
    let refused = prompt(&mut rpc, &opened);
    assert_eq!(refused["error"]["code"], -32603, "{refused}");
    assert!(refused["error"]["data"].as_str().is_some_and(|d| d.starts_with("no model configured")), "{refused}");
    rpc.kill_and_wait();
}

/// A provider that rejects the credential mid-turn asks for a login too; any other provider error
/// stays an internal error. Kimi packages/acp-server/test/turn-failure.test.ts:138 and
/// events-map.test.ts:29-42.
#[test]
fn acp_rejected_credential_mid_turn_is_auth_required() {
    let (mut rpc, _home) = acp(json!([
        { "error": "401 the credentials were rejected", "kind": "auth", "retryable": false },
        { "error": "boom", "kind": "invalid_request", "retryable": false },
    ]));
    let _ = call(&mut rpc, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    let cwd = tempfile::tempdir().unwrap();
    let opened = call(&mut rpc, "session/new", json!({ "cwd": cwd.path(), "mcpServers": [] }));
    let rejected = prompt(&mut rpc, &opened);
    assert_eq!(rejected["error"]["code"], AUTH_REQUIRED, "{rejected}");
    assert!(rejected["error"]["data"].as_str().is_some_and(|d| d.contains("credentials were rejected")), "{rejected}");
    let other = prompt(&mut rpc, &opened);
    assert_eq!(other["error"]["code"], -32603, "{other}");
    rpc.kill_and_wait();
}

/// `mare login` and `mare logout` in another process take effect in a running server, both for
/// opening sessions and in one already open.
#[test]
fn acp_login_and_logout_clear_and_set_the_gate() {
    let compat = Compat::new(Some("compat/chat"));
    let mut rpc = compat.serve(&[], None);
    assert_asks_to_log_in(&compat.open(&mut rpc));

    let log_in = || compat.run(&["login", "compat", "--with-api-key"], "test-key-0123456789\n");
    log_in();
    let opened = compat.open(&mut rpc);
    assert!(opened["result"]["sessionId"].is_string(), "{opened}");

    compat.run(&["logout", "compat"], "");
    assert_asks_to_log_in(&prompt(&mut rpc, &opened));

    log_in();
    let sent = prompt(&mut rpc, &opened);
    assert_eq!(sent["error"]["code"], -32603, "sent, and the endpoint is closed: {sent}");
    rpc.kill_and_wait();
}

/// A keyless local provider names its models only in its listing, which is still on its way when
/// the session's host is ready: the session opens once the list has arrived.
#[tokio::test(flavor = "multi_thread")]
async fn acp_session_open_waits_for_a_keyless_providers_model_list() {
    let server = MockServer::start().await;
    let listing = Resp::status(200, json!({ "data": [{ "id": "local-model" }] }).to_string());
    server.route("/v1/models", vec![listing.chunked(vec![1], 700)]);
    let local = Compat::keyless(&format!("{}/v1", server.base));
    let mut rpc = local.serve(&[], None);
    let opened = local.open(&mut rpc);
    assert!(opened["result"]["sessionId"].is_string(), "{opened}");
    rpc.kill_and_wait();
}

/// With nothing logged in and no local endpoint answering, a session does not open.
#[test]
fn acp_session_without_a_model_or_a_login_is_auth_required() {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let local = Compat::keyless(&format!("http://127.0.0.1:{port}/v1"));
    let mut rpc = local.serve(&[], None);
    let refused = local.open(&mut rpc);
    assert_eq!(refused["error"]["code"], AUTH_REQUIRED, "{refused}");
    let why = refused["error"]["data"].as_str().unwrap_or_default();
    assert!(why.contains("no model configured"), "{refused}");
    rpc.kill_and_wait();
}

/// A refused fork of an open session leaves no new session behind.
#[tokio::test(flavor = "multi_thread")]
async fn acp_refused_fork_of_an_open_session_saves_nothing() {
    let server = MockServer::start().await;
    let reply = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    server.route("/v1/chat/completions", vec![Resp::sse(reply)]);
    let compat = Compat::configured(
        tempfile::tempdir().unwrap(),
        &format!(
            "mare.setup {{ model = 'compat/chat', providers = {{ compat = {{
               wire = 'openai-chat', base_url = '{}/v1', api_key_env = 'FIXTURE_KEY', list_models = false,
               models = {{ {{ model_id = 'chat', context_window = 128000, max_output = 8192 }} }} }} }} }}",
            server.base
        ),
    );
    compat.run(&["login", "compat", "--with-api-key"], "test-key-0123456789\n");
    let mut rpc = compat.serve(&[], None);
    let opened = compat.open(&mut rpc);
    let answered = prompt(&mut rpc, &opened);
    assert_eq!(answered["result"]["stopReason"], "end_turn", "{answered}");
    let saved = |rpc: &mut RpcClient| {
        let listed = call(rpc, "session/list", json!({ "cwd": compat.ws.path() }));
        listed["result"]["sessions"].as_array().unwrap_or_else(|| panic!("{listed}")).len()
    };
    let before = saved(&mut rpc);

    compat.run(&["logout", "compat"], "");
    let params = json!({ "sessionId": opened["result"]["sessionId"], "cwd": compat.ws.path(), "mcpServers": [] });
    assert_asks_to_log_in(&call(&mut rpc, "session/fork", params));
    assert_eq!(saved(&mut rpc), before);
    rpc.kill_and_wait();
}
