//! Permission presets as ACP session modes: what an editor is offered, what a switch changes, and
//! what an untrusted folder keeps out of reach. Writes go through mare's own `write` tool, which
//! asks the same way on every platform.

use super::*;
use std::path::{Path, PathBuf};

struct Dirs {
    home: tempfile::TempDir,
    ws: tempfile::TempDir,
}

impl Dirs {
    fn new() -> Self {
        Self { home: tempfile::tempdir().unwrap(), ws: tempfile::tempdir().unwrap() }
    }

    fn cwd(&self) -> PathBuf {
        dunce::canonicalize(self.ws.path()).unwrap()
    }

    /// Start `mare acp` in the workspace and open a session; returns the `session/new` response.
    fn open(&self, script: Value, args: &[&str]) -> (RpcClient, Value) {
        let cwd = self.cwd();
        let mut all = vec!["-C", cwd.to_str().unwrap()];
        all.extend(args);
        let mut rpc = acp_in_home(self.home.path(), script, &all, &[]);
        let _ = rpc.call_raw("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }), |_| json!(null));
        let opened = rpc.call_raw("session/new", json!({ "cwd": cwd, "mcpServers": [] }), |_| json!(null));
        assert!(opened["result"]["sessionId"].is_string(), "{opened}");
        (rpc, opened)
    }
}

fn session_id(opened: &Value) -> String {
    opened["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{opened}")).to_string()
}

/// The faux turn that writes `path` once.
fn write_turn(path: &Path) -> [Value; 2] {
    [
        json!({ "tool_calls": [{ "name": "write", "arguments": { "path": path, "content": "hello\n" } }] }),
        json!({ "text": "done" }),
    ]
}

/// Run one prompt, answer each permission request with `answer`, and return how many came.
fn prompt_asks(rpc: &mut RpcClient, sid: &str, answer: &str) -> usize {
    let mut asks = 0;
    let resp = rpc.call_raw(
        "session/prompt",
        json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "write it" }] }),
        |req| {
            if req["method"] != "session/request_permission" {
                return json!(null);
            }
            asks += 1;
            json!({ "outcome": { "outcome": "selected", "optionId": answer } })
        },
    );
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    asks
}

/// The `mode` entry of a `configOptions` holder (a response result or an update).
fn mode_option(holder: &Value) -> &Value {
    let options = holder["configOptions"].as_array().unwrap_or_else(|| panic!("no configOptions: {holder}"));
    options.iter().find(|o| o["id"] == "mode").unwrap_or_else(|| panic!("no mode option: {holder}"))
}

/// The current mode of a session-opening response, which both views must agree on.
fn opened_mode(opened: &Value) -> &str {
    let result = &opened["result"];
    let current = result["modes"]["currentModeId"].as_str().unwrap_or_else(|| panic!("no modes: {opened}"));
    assert_eq!(mode_option(result)["currentValue"], current, "{opened}");
    current
}

/// Read until the reply `id` and both updates of a switch to `mode` are in; their order is free.
fn read_switch(rpc: &mut RpcClient, id: u64, mode: &str) -> Value {
    let (mut reply, mut mode_seen, mut option_seen) = (None, false, false);
    while reply.is_none() || !mode_seen || !option_seen {
        let m = rpc.read();
        let update = &m["params"]["update"];
        if m.get("method").is_none() && m["id"] == id {
            assert!(m.get("error").is_none(), "{m}");
            reply = Some(m);
        } else if update["sessionUpdate"] == "current_mode_update" {
            assert_eq!(update["currentModeId"], mode, "{m}");
            mode_seen = true;
        } else if update["sessionUpdate"] == "config_option_update" {
            option_seen |= mode_option(update)["currentValue"] == mode;
        }
    }
    reply.unwrap()
}

fn set_mode(rpc: &mut RpcClient, sid: &str, mode: &str) -> u64 {
    rpc.request("session/set_mode", json!({ "sessionId": sid, "modeId": mode }))
}

/// `session/new` lists the presets, the user's own included, both as modes and as the `mode` option
/// (Kimi packages/acp-server/test/config.test.ts:101 "advertises mode + model pickers", :116
/// "advertises the first-class modes state" and :132 on descriptions).
#[test]
fn acp_new_session_offers_the_permission_presets_as_modes() {
    let dirs = Dirs::new();
    std::fs::create_dir_all(dirs.home.path().join("config")).unwrap();
    std::fs::write(
        dirs.home.path().join("config/init.lua"),
        r#"mare.plugin("permissions", { presets = { review = { like = "read-only", desc = "look, do not touch" } } })"#,
    )
    .unwrap();
    let (mut rpc, opened) = dirs.open(json!([]), &["--trust"]);

    assert_eq!(opened_mode(&opened), "auto");
    let modes = opened["result"]["modes"]["availableModes"].as_array().unwrap();
    let ids: Vec<&str> = modes.iter().filter_map(|m| m["id"].as_str()).collect();
    assert_eq!(ids, ["read-only", "auto", "full-access", "review"], "{opened}");
    assert_eq!(modes[3]["description"], "look, do not touch", "{opened}");
    let option = mode_option(&opened["result"]);
    assert_eq!(option["category"], "mode", "{option}");
    let choices: Vec<(&Value, &Value)> =
        option["options"].as_array().unwrap().iter().map(|o| (&o["value"], &o["description"])).collect();
    let expected: Vec<(&Value, &Value)> = modes.iter().map(|m| (&m["id"], &m["description"])).collect();
    assert_eq!(choices, expected, "{opened}");
    rpc.kill_and_wait();
}

/// `session/set_mode` changes what is enforced, not just the label, and both updates arrive (Kimi
/// config.test.ts:148 "pushes current_mode_update alongside config_option_update").
#[test]
fn acp_set_mode_switches_the_enforced_preset_and_pushes_both_updates() {
    let dirs = Dirs::new();
    let first = write_turn(&dirs.cwd().join("a.txt"));
    let second = write_turn(&dirs.cwd().join("b.txt"));
    let script = json!([first, second].concat());
    let (mut rpc, opened) = dirs.open(script, &["--trust", "--set", "plugins.permissions.preset=read-only"]);
    let sid = session_id(&opened);
    assert_eq!(opened_mode(&opened), "read-only");
    assert_eq!(prompt_asks(&mut rpc, &sid, "reject-once"), 1);

    let id = set_mode(&mut rpc, &sid, "auto");
    let reply = read_switch(&mut rpc, id, "auto");
    assert_eq!(reply["result"], json!({}), "{reply}");
    assert_eq!(prompt_asks(&mut rpc, &sid, "reject-once"), 0);
    assert!(dirs.cwd().join("b.txt").exists());
    rpc.kill_and_wait();
}

/// The `mode` option is the same switch: the reply carries the new value and `current_mode_update`
/// arrives too (Kimi config.test.ts:234 "session/set_config_option mode also pushes
/// current_mode_update", :254 "updates the returned snapshot").
#[test]
fn acp_mode_config_option_switches_the_mode() {
    let dirs = Dirs::new();
    let (mut rpc, opened) = dirs.open(json!([]), &["--trust"]);
    let id = rpc.request(
        "session/set_config_option",
        json!({ "sessionId": session_id(&opened), "configId": "mode", "value": "read-only" }),
    );
    let reply = read_switch(&mut rpc, id, "read-only");
    assert_eq!(mode_option(&reply["result"])["currentValue"], "read-only", "{reply}");
    rpc.kill_and_wait();
}

/// A refused switch reports no new mode, also not when the next turn makes the session compare its
/// state with what the client was told (Kimi config.test.ts:208 "propagates plan errors without
/// reporting a new mode").
#[test]
fn acp_unknown_mode_is_refused_without_an_update() {
    let dirs = Dirs::new();
    let (mut rpc, opened) = dirs.open(json!([{ "text": "hi" }]), &["--trust"]);
    let sid = session_id(&opened);
    let refused = set_mode(&mut rpc, &sid, "nope");
    let (refused, mut updates) = read_until(&mut rpc, refused, Some(&sid));
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    let turn = rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "hi" }] }));
    updates.extend(read_until(&mut rpc, turn, Some(&sid)).1);
    assert!(updates.iter().any(|u| u["sessionUpdate"] == "agent_message_chunk"), "{updates:?}");
    assert!(updates.iter().all(|u| u["sessionUpdate"] != "current_mode_update"), "{updates:?}");
    rpc.kill_and_wait();
}

/// In a trusted folder the editor's pick is the confirmation for full access: the switch needs no
/// mare UI, and a write the `auto` sandbox denied then runs without a request.
#[test]
fn acp_full_access_needs_no_second_confirmation_in_a_trusted_folder() {
    let dirs = Dirs::new();
    // not under the temp dir, which `auto` may write
    let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let file = dunce::canonicalize(outside.path()).unwrap().join("note.txt");
    let turn = write_turn(&file);
    let (mut rpc, opened) = dirs.open(json!([turn.clone(), turn].concat()), &["--trust"]);
    let sid = session_id(&opened);
    assert_eq!(prompt_asks(&mut rpc, &sid, "reject-once"), 0);
    assert!(!file.exists(), "auto must not write outside the workspace");

    let id = set_mode(&mut rpc, &sid, "full-access");
    read_switch(&mut rpc, id, "full-access");
    assert_eq!(prompt_asks(&mut rpc, &sid, "reject-once"), 0);
    assert!(file.exists());
    rpc.kill_and_wait();
}

/// An untrusted folder offers no mode above its ceiling and refuses one named anyway, so the editor
/// cannot raise permissions there (Kimi packages/acp-server/test/managed-policy-model.test.ts:118
/// "offers only the choices a policy ... accepts").
#[test]
fn acp_untrusted_folder_offers_and_accepts_no_mode_above_its_ceiling() {
    let dirs = Dirs::new();
    let script = json!(write_turn(&dirs.cwd().join("a.txt")));
    let (mut rpc, opened) = dirs.open(script, &["--no-trust"]);
    let sid = session_id(&opened);
    assert_eq!(opened_mode(&opened), "read-only");
    let modes = opened["result"]["modes"]["availableModes"].as_array().unwrap();
    let ids: Vec<&str> = modes.iter().filter_map(|m| m["id"].as_str()).collect();
    assert_eq!(ids, ["read-only"], "{opened}");
    let values: Vec<&str> = mode_option(&opened["result"])["options"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|o| o["value"].as_str())
        .collect();
    assert_eq!(values, ["read-only"], "{opened}");

    let mut updates = Vec::new();
    for mode in ["auto", "full-access"] {
        let id = set_mode(&mut rpc, &sid, mode);
        let (refused, seen) = read_until(&mut rpc, id, Some(&sid));
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
        updates.extend(seen);
    }
    let listed = rpc.request("session/list", json!({}));
    updates.extend(read_until(&mut rpc, listed, Some(&sid)).1);
    assert!(updates.iter().all(|u| u["sessionUpdate"] != "current_mode_update"), "{updates:?}");
    assert_eq!(prompt_asks(&mut rpc, &sid, "reject-once"), 1);
    assert!(!dirs.cwd().join("a.txt").exists());
    rpc.kill_and_wait();
}

/// The mode is part of the session: resuming, loading and forking it all open in it (Kimi
/// config.test.ts:183 "reports a persisted plan mode on session resume").
#[test]
fn acp_mode_survives_resume_load_and_fork() {
    let dirs = Dirs::new();
    let (mut rpc, opened) = dirs.open(json!([{ "text": "hi" }]), &["--trust"]);
    let sid = session_id(&opened);
    assert_eq!(prompt_asks(&mut rpc, &sid, "reject-once"), 0);
    let id = set_mode(&mut rpc, &sid, "read-only");
    read_switch(&mut rpc, id, "read-only");

    let session = json!({ "sessionId": sid, "cwd": dirs.cwd(), "mcpServers": [] });
    let forked = rpc.call_raw("session/fork", session.clone(), |_| json!(null));
    assert_eq!(opened_mode(&forked), "read-only");
    for method in ["session/resume", "session/load"] {
        let closed = rpc.call_raw("session/close", json!({ "sessionId": sid }), |_| json!(null));
        assert!(closed.get("result").is_some(), "{closed}");
        let restored = rpc.call_raw(method, session.clone(), |_| json!(null));
        assert_eq!(opened_mode(&restored), "read-only", "{method}");
    }
    rpc.kill_and_wait();
}

/// A preset switched by something other than the client reaches it too, as in dim
/// crates/dim-acp/src/gateway.rs:4652 (which has no isolated test for it).
#[test]
fn acp_mode_changed_by_a_plugin_reaches_the_client() {
    let dirs = Dirs::new();
    let plugins = dirs.home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("fixture-mode.lua"),
        r#"return {
    name = "fixture-mode",
    inject = { "commands", "permissions" },
    apply = function(ctx)
        ctx.commands:register("fixture-mode", {
            description = "Switch to read-only",
            run = function()
                ctx.permissions:set("read-only")
                return "switched"
            end,
        })
    end,
}"#,
    )
    .unwrap();
    let (mut rpc, opened) = dirs.open(json!([]), &["--trust"]);
    assert_eq!(opened_mode(&opened), "auto");
    let id = rpc.request(
        "session/prompt",
        json!({ "sessionId": session_id(&opened), "prompt": [{ "type": "text", "text": "/fixture-mode" }] }),
    );
    let reply = read_switch(&mut rpc, id, "read-only");
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    rpc.kill_and_wait();
}

/// Applying a preset resets the session's grants, so picking the mode that is already current must
/// not: what the user allowed for this session stays allowed.
#[test]
fn acp_picking_the_current_mode_keeps_session_grants() {
    let dirs = Dirs::new();
    let turn = write_turn(&dirs.cwd().join("a.txt"));
    let script = json!([turn.clone(), turn].concat());
    let (mut rpc, opened) = dirs.open(script, &["--trust", "--set", "plugins.permissions.preset=read-only"]);
    let sid = session_id(&opened);
    assert_eq!(prompt_asks(&mut rpc, &sid, "allow-always"), 1);

    let again = rpc.call_raw("session/set_mode", json!({ "sessionId": sid, "modeId": "read-only" }), |_| json!(null));
    assert_eq!(again["result"], json!({}), "{again}");
    assert_eq!(prompt_asks(&mut rpc, &sid, "reject-once"), 0);
    rpc.kill_and_wait();
}
