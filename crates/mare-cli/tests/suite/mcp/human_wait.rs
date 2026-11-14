//! A real stdio server waits for an input callback longer than both tools/call budgets.
use super::*;

#[tokio::test]
async fn mcp_human_input_pauses_both_budgets_and_resumes_the_idle_timer() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "human-wait");
        let spec = with(fake.entry(json!({"tools": ["elicit", "elicit_slow"]})), json!({"name": "human-wait"}));
        let h = env.host().no_session().build().await;
        global(&h, "SPEC", mare_shared::lua::json_to_lua(h.lua(), &spec).unwrap());
        exec(
            &h,
            r#"
            CL = mare.mcp.connect(SPEC)
            ANSWER = "Ada"
            INPUT_OPEN = false
            RELEASE_INPUT = false
            mare.ui.input = function()
                INPUT_OPEN = true
                while not RELEASE_INPUT do mare.task.sleep(5) end
                INPUT_OPEN = false
                return ANSWER
            end
            EVENTS = mare.task.spawn(function()
                while true do
                    local e = CL:next_event()
                    if not e then return end
                    if e.type == "elicit" then
                        local name = mare.ui.input({title = e.params.message})
                        ANSWERED_AT = mare.task.clock()
                        CL:respond(e.id, name and {action = "accept", content = {name = name}} or {action = "cancel"})
                    end
                end
            end)
        "#,
        )
        .await;
        for (tool, cancel) in [("elicit", false), ("elicit", true), ("elicit_slow", false)] {
            global(&h, "TOOL", tool);
            global(&h, "CANCEL_INPUT", cancel);
            exec(
                &h,
                r#"
                DONE = false
                RELEASE_INPUT = false
                ANSWER = "Ada"
                if CANCEL_INPUT then ANSWER = nil end
                CALL = mare.task.spawn(function()
                    OK, RESULT = pcall(CL.call, CL, TOOL, {}, {timeout_ms = 100})
                    FINISHED_AT = mare.task.clock()
                    DONE = true
                end)
            "#,
            )
            .await;
            wait_until(5, "the server's blocking input callback", || {
                let h = h.clone();
                async move { eval::<bool>(&h, "return INPUT_OPEN").await }
            })
            .await;
            // 100ms idle and 1000ms total must both stop during the user's input.
            tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            assert!(!eval::<bool>(&h, "return DONE").await, "human input consumed the call budget");
            exec(&h, "RELEASE_INPUT = true").await;
            wait_until(5, "call completion after answering", || {
                let h = h.clone();
                async move { eval::<bool>(&h, "return DONE").await }
            })
            .await;
            if tool == "elicit_slow" {
                let (ok, error, active): (bool, String, f64) =
                    eval(&h, "return OK, tostring(RESULT), FINISHED_AT - ANSWERED_AT").await;
                assert!(!ok && error.contains("timed out after 100ms"), "{error}");
                assert!((50.0..500.0).contains(&active), "idle timer did not resume: {active}ms");
            } else {
                let (ok, action): (bool, String) =
                    eval(&h, "return OK, OK and RESULT.content[1].text or tostring(RESULT)").await;
                assert!(ok, "{action}");
                assert_eq!(action, if cancel { "cancel" } else { "accept" });
            }
        }
        exec(&h, "CL:close()").await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn registered_mcp_tool_keeps_agent_tui_input_outside_outer_timeout() {
    local(async {
        let env = TestEnv::new().await;
        let fake = Fake::new(&env, "pipeline-human-wait");
        let cfg = json!({"plugins": {
            "tools": {"timeout_ms": 100},
            "mcp": {"servers": {"human": with(fake.entry(json!({"tools":["elicit"]})),
                json!({"tier":"direct", "required":true, "call_timeout_ms":100}))}}
        }});
        let script = json!([
            {"tool_calls":[{"name":"mcp__human__elicit", "arguments":{}}]},
            {"text":"completed"}
        ]);
        let mut opts = env.host().faux(script).config(cfg).no_session().opts;
        opts.mode = mare_shared::ui::Mode::Tui;
        let ui = mare_shared::ui::UiShared::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        *ui.tx.write().unwrap() = Some(tx);
        let h = mare_host::Host::with_ui(opts, ui).await.unwrap();
        expose(&h);
        exec(&h, "C:on('tool/after', function(result) TOOL_RESULT = result; return result end)").await;
        let host = h.clone();
        let prompt = tokio::task::spawn_local(async move { host.prompt("ask for my name", json!({})).await });
        let input = tokio::time::timeout(std::time::Duration::from_secs(WAIT_SECS), async {
            loop {
                match rx.recv().await.unwrap() {
                    mare_shared::ui::UiCmd::Select { reply, .. } => {
                        reply
                            .send(Some(mare_shared::ui::SelectReply {
                                index: 0,
                                tab: 0,
                                key: None,
                                filter: String::new(),
                            }))
                            .unwrap();
                    }
                    mare_shared::ui::UiCmd::Input { reply, .. } => break reply,
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        assert!(!prompt.is_finished(), "outer tool timeout consumed human input time");
        input.send(Some("Ada".into())).unwrap();
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(WAIT_SECS), prompt).await.unwrap().unwrap().unwrap();
        assert_eq!(result["text"], "completed", "{result}");
        assert!(fake.lines().iter().any(|line| line == "tools/call"));
        assert!(
            eval::<bool>(
                &h,
                "return TOOL_RESULT ~= nil and not TOOL_RESULT.is_error and TOOL_RESULT.content[1].text == 'accept'"
            )
            .await
        );
        h.shutdown().await;
    })
    .await
}

#[test]
fn registered_mcp_tool_keeps_rpc_ui_callback_outside_outer_timeout() {
    use std::io::BufReader;
    use std::process::{Command, Stdio};
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("faux.json");
    std::fs::write(
        &script,
        json!([
            {"tool_calls":[{"name":"mcp__human__elicit", "arguments":{}}]},
            {"text":"completed"}
        ])
        .to_string(),
    )
    .unwrap();
    let log = home.path().join("mcp.log");
    let config = json!({"log":log,"tools":["elicit"]}).to_string();
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    std::fs::write(
        home.path().join("config/init.lua"),
        format!(
            r#"
        mare.setup {{ model = "faux/echo" }}
        mare.plugin("tools", {{ timeout_ms = 100 }})
        mare.plugin("mcp", {{ servers = {{ human = {{
            command = {}, args = {{ "scripted", {} }},
            tier = "direct", required = true, call_timeout_ms = 100
        }} }} }})
    "#,
            serde_json::to_string(fake_mcp_bin()).unwrap(),
            serde_json::to_string(&config).unwrap()
        ),
    )
    .unwrap();
    let mut child = Command::new(mare_bin())
        .args(["--rpc", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({"capabilities":{"ui":true,"approvals":true}}), |_| json!(null));
    assert!(init.get("error").is_none(), "{init}");
    let mut inputs = 0;
    let done =
        rpc.call("prompt", json!({"text":"ask my name", "wait":true}), |call| match call["method"].as_str().unwrap() {
            "ui.select" => json!({"index":0}),
            "ui.input" => {
                inputs += 1;
                std::thread::sleep(std::time::Duration::from_millis(1200));
                json!({"text":"Ada"})
            }
            "approval.request" => json!({"decision":"allow"}),
            other => panic!("unexpected callback {other}: {call}"),
        });
    assert_eq!(inputs, 1, "registered tool did not reach real RPC input: {done}");
    assert_eq!(done["result"]["result"]["text"], "completed", "{done}");
    assert!(std::fs::read_to_string(log).unwrap().contains("tools/call"));
    let tool = done["result"]["result"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool_result")
        .unwrap();
    assert_ne!(tool["is_error"], true, "{tool}");
    assert_eq!(tool["content"][0]["text"], "accept", "{tool}");
    rpc.call("shutdown", json!({}), |_| json!(null));
    assert!(child.wait().unwrap().success());
}
