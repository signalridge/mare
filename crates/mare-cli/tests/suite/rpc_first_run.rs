//! A first run in an RPC UI (`mare --web`): the guided sign-in and advice the frontend can act
//! on.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::common::rpc::RpcClient;
use crate::common::*;
use serde_json::{Value, json};

/// `mare --rpc` on an empty home under `root`, inheriting no provider credential.
fn rpc(home: &Path, root: &Path, args: &[&str], env: &[(&str, String)]) -> RpcClient {
    let mut cmd = mare_cmd();
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy().into_owned();
        if ["_API_KEY", "_TOKEN"].iter().any(|s| key.ends_with(s)) || key.starts_with("AWS_") {
            cmd.env_remove(&key);
        }
    }
    cmd.args(["--rpc", "--yolo"]).args(args).current_dir(root).env("MARE_HOME", home);
    cmd.envs(env.iter().map(|(k, v)| (k, v)).collect::<BTreeMap<_, _>>());
    RpcClient::spawn_cmd(&mut cmd)
}

/// Records every `ui.select` and dismisses it.
fn dismiss_selects(client: &mut RpcClient) -> Arc<Mutex<Vec<Value>>> {
    let selects: Arc<Mutex<Vec<Value>>> = Arc::default();
    let seen = selects.clone();
    client.on_method = Some(Box::new(move |client, msg| {
        if msg["method"] == "ui.select" {
            seen.lock().unwrap().push(msg["params"].clone());
            client.send(json!({ "id": msg["id"], "result": { "index": null } }));
            return true;
        }
        false
    }));
    selects
}

/// Dispatches incoming messages until `done` or `timeout`; says whether `done` was met.
fn pump(client: &mut RpcClient, timeout: Duration, mut done: impl FnMut(&RpcClient) -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while !done(client) {
        let Some(msg) = client.read_timeout(deadline.saturating_duration_since(Instant::now())) else {
            return false;
        };
        client.dispatch(msg);
    }
    true
}

/// The reason a prompt is refused with when no model is configured.
fn refusal(client: &mut RpcClient) -> String {
    let session_id = client.session_id();
    client.call("agent.prompt", json!({ "session_id": session_id, "input": "hi" }));
    let done = client.wait_event("turn/completed");
    let reason = done["data"]["error"]["message"].as_str().unwrap_or_default().to_string();
    assert!(reason.contains("no model configured"), "expected a no-model refusal: {done}");
    reason
}

#[tokio::test]
async fn rpc_with_a_ui_offers_the_first_run_guide_without_the_plugin_chooser() {
    local(async {
        let mut env = TestEnv::new().await;
        // a reachable plugins catalog: the chooser would open its own select if it ran
        let _catalog = super::packages::catalog(&mut env);
        let mut client = rpc(env.home.path(), &env.cwd, &[], &[]);
        let selects = dismiss_selects(&mut client);
        client.call("initialize", json!({ "protocol_version": "3.0", "capabilities": { "ui": true } }));

        let count = selects.clone();
        assert!(
            pump(&mut client, Duration::from_secs(30), |_| !count.lock().unwrap().is_empty()),
            "no first-run guide"
        );
        let first = selects.lock().unwrap()[0].clone();
        let items = first["items"].as_array().expect("select items");
        assert!(items.iter().any(|i| i["label"] == "openai"), "{first}");

        let count = selects.clone();
        assert!(
            !pump(&mut client, Duration::from_secs(5), |_| count.lock().unwrap().len() > 1),
            "the plugin chooser is TUI-only: {:?}",
            selects.lock().unwrap()
        );
        assert!(!env.home.path().join("config/auth.json").exists(), "a dismissed guide stored a credential");
        client.shutdown_and_wait();
    })
    .await
}

#[test]
fn rpc_no_model_advice_follows_whether_a_ui_can_run_slash_commands() {
    for ui in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let mut client = rpc(&root.path().join("home"), root.path(), &[], &[]);
        let selects = dismiss_selects(&mut client);
        client.call("initialize", json!({ "protocol_version": "3.0", "capabilities": { "ui": ui } }));
        let reason = refusal(&mut client);
        if ui {
            assert!(reason.contains("/login"), "{reason}");
        } else {
            assert!(reason.contains("mare login") && !reason.contains("/login"), "{reason}");
            assert!(selects.lock().unwrap().is_empty(), "no UI, no guide: {:?}", selects.lock().unwrap());
        }
        client.shutdown_and_wait();
    }
}
