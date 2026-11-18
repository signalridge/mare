use super::*;

#[test]
fn rpc_c9_ui_forwarding_select_callbacks_editor_widgets_and_questions() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("c9_ui_probe.lua"),
        r#"return { name = "c9-ui-probe", inject = { "commands", "ui" }, apply = function(ctx)
      ctx.commands:register("c9-select", { run = function()
        local idx, tab, key, filter = ctx.ui:select({
          title = "Pick",
          title_right = mare.ui.Line({ mare.ui.Span("Sort") }),
          tabs = {
            {
              name = "One",
              items = {
                { id = "a", label = "Alpha", detail = "d1", preview = mare.ui.Markdown("prev **a**"), lines = { "r1", "r2" } },
                { label = "Hdr", header = true },
                { label = "Dis", disabled = true },
              },
              selected = 1,
            },
          },
          tab = 1,
          filter = "al",
          kind = "list",
          keys = { "w", { key = "ctrl+d", label = "delete" } },
          vim = true,
          on_highlight = function(i, tb)
            return mare.ui.Line({ mare.ui.Span("hi:" .. i .. ":" .. tb) })
          end,
          on_open = function(sel)
            assert(sel:is_open())
            sel:update({ items = { "Updated" } })
          end,
        })
        assert(idx == 1 and tab == 1 and key == "w" and filter == "al", "unexpected select return")
        ctx.ui:notify("c9-select:ok", "info")
      end })
      ctx.commands:register("c9-widgets", { run = function()
        local ed = ctx.ui:editor({ title = "Edit", prefill = "abc" })
        assert(ed == "edited text", "unexpected editor result")
        ctx.ui:set_editor("new", { keep_draft = true, prepend = true })
        ctx.ui:editor_hint("hint")
        ctx.ui:editor_config({ prompt = ">" })
        ctx.ui:widget("w1", { slot = "above-editor", order = 2, render = function() return mare.ui.Line("wid") end })
        ctx.ui:status("s1", { align = "left", order = 1, render = function() return mare.ui.Line("stat") end })
        ctx.ui:invalidate("s1")
        local qres, qerr = ctx.ui:questions({
          title = "Qs",
          questions = {
            {
              id = "q1",
              header = "H",
              question = "Which?",
              options = { { label = "A", description = "d", recommended = true } },
              multi_select = true,
              preview = "p",
            },
          },
        })
        assert(qerr == nil and qres and qres.answers and qres.answers.q1 and qres.answers.q1.selected[1] == "A")
        ctx.ui:notify("c9-widgets:ok", "info")
      end })
    end }"#,
    )
    .unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({"capabilities": {"ui": true}}), |_| json!(null));

    let cmd_id = c.request("command.run", json!({"text": "/c9-select"}));
    let mut select_req_id = None;
    let mut select_params = Value::Null;
    let mut saw_update = false;
    let mut highlight_id = None;
    let mut highlight_preview = None;
    let mut select_notes = Vec::new();
    let cmd_res = loop {
        let m = c.read();
        if m.get("method").and_then(Value::as_str) == Some("ui.select") {
            select_req_id = m.get("id").cloned();
            select_params = m["params"].clone();
            let sid = select_params["selectId"].as_str().unwrap().to_string();
            highlight_id = Some(c.request("ui.select.highlight", json!({"selectId": sid, "index": 0, "tab": 0})));
            continue;
        }
        if m.get("method").and_then(Value::as_str) == Some("ui.select.update") {
            saw_update = m["params"]["items"][0]["label"] == "Updated";
            if highlight_preview.is_some()
                && let Some(id) = select_req_id.take()
            {
                c.send(json!({"jsonrpc":"2.0","id":id,"result":{"index":0,"tab":0,"key":"w","filter":"al"}}));
            }
            continue;
        }
        if m.get("method").and_then(Value::as_str) == Some("ui.notify") && m.get("id").is_none() {
            select_notes.push(m["params"].clone());
            continue;
        }
        if Some(&m["id"]) == highlight_id.as_ref().map(|id| json!(id)).as_ref() {
            highlight_preview = m["result"]["preview"].as_str().map(str::to_string);
            if saw_update && let Some(id) = select_req_id.take() {
                c.send(json!({"jsonrpc":"2.0","id":id,"result":{"index":0,"tab":0,"key":"w","filter":"al"}}));
            }
            continue;
        }
        if m["id"] == cmd_id {
            break m;
        }
    };
    assert!(cmd_res.get("error").is_none(), "{cmd_res}");
    assert!(
        !select_notes.iter().any(|p| p["level"] == "error"),
        "c9-select emitted error notification: {select_notes:?}"
    );
    assert!(
        select_notes.iter().any(|p| p["text"] == "c9-select:ok" && p["level"] == "info"),
        "c9-select did not complete post-assert notify: {select_notes:?}"
    );
    assert_eq!(select_params["titleRight"], "Sort");
    assert_eq!(select_params["filter"], "al");
    assert_eq!(select_params["kind"], "list");
    assert_eq!(select_params["vim"], true);
    assert_eq!(select_params["hasHighlight"], true);
    assert_eq!(select_params["tabs"][0]["name"], "One");
    assert_eq!(select_params["tabs"][0]["items"][0]["preview"], "prev a");
    assert_eq!(select_params["tabs"][0]["items"][0]["lines"], json!(["r1", "r2"]));
    assert_eq!(select_params["tabs"][0]["items"][1]["header"], true);
    assert_eq!(select_params["tabs"][0]["items"][2]["disabled"], true);
    assert_eq!(select_params["keys"][0]["key"], "w");
    assert_eq!(select_params["keys"][1]["key"], "ctrl+d");
    assert_eq!(highlight_preview.as_deref(), Some("hi:1:1"));
    assert!(saw_update, "on_open sel:update must emit ui.select.update");

    let mut seen_notes = Vec::new();
    let mut editor_params = Value::Null;
    let mut questions_params = Value::Null;
    let w_id = c.request("command.run", json!({"text": "/c9-widgets"}));
    let w_res = loop {
        let m = c.read();
        if let Some(method) = m.get("method").and_then(Value::as_str) {
            if let Some(id) = m.get("id") {
                let res = match method {
                    "ui.editor" => {
                        editor_params = m["params"].clone();
                        json!({"text": "edited text"})
                    }
                    "ui.questions" => {
                        questions_params = m["params"].clone();
                        json!({"answers": {"q1": {"selected": ["A"]}}})
                    }
                    _ => json!(null),
                };
                c.send(json!({"jsonrpc":"2.0","id":id,"result":res}));
            } else if method.starts_with("ui.") {
                seen_notes.push((method.to_string(), m["params"].clone()));
            }
            continue;
        }
        if m["id"] == w_id {
            break m;
        }
    };
    assert!(w_res.get("error").is_none(), "{w_res}");
    assert!(
        !seen_notes.iter().any(|(m, p)| m == "ui.notify" && p["level"] == "error"),
        "c9-widgets emitted error notification: {seen_notes:?}"
    );
    assert!(
        seen_notes.iter().any(|(m, p)| m == "ui.notify" && p["text"] == "c9-widgets:ok" && p["level"] == "info"),
        "c9-widgets did not complete post-assert notify: {seen_notes:?}"
    );
    assert_eq!(editor_params, json!({"title": "Edit", "prefill": "abc"}));
    assert_eq!(questions_params["title"], "Qs");
    assert_eq!(questions_params["questions"][0]["multiSelect"], true);
    assert!(
        seen_notes
            .iter()
            .any(|(m, p)| m == "ui.set_editor" && p["text"] == "new" && p["keepDraft"] == true && p["prepend"] == true)
    );
    assert!(seen_notes.iter().any(|(m, p)| m == "ui.editor_hint" && p["text"] == "hint"));
    assert!(seen_notes.iter().any(|(m, p)| m == "ui.editor_config" && p["prompt"] == ">"));
    assert!(
        seen_notes
            .iter()
            .any(|(m, p)| m == "ui.widget" && p["id"] == "w1" && p["slot"] == "above-editor" && p["text"] == "wid")
    );
    assert!(seen_notes.iter().any(|(m, p)| m == "ui.status"
        && p["id"] == "left"
        && p["align"] == "left"
        && p["text"].as_str().is_some_and(|t| t.contains("stat"))));

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}

#[test]
fn rpc_native_human_receipts_authorize_protected_root_and_child_calls() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("protected-fixture.lua"),
        r#"
        return {name="protected-fixture",inject={"tools","policy"},apply=function(ctx)
            local secret="HIDDEN_PROTECTED_TEXT_71"
            local lease=mare.projection.register(secret)
            ctx:effect(function() return function() lease:close() end end)
            ctx.policy:voter("tool/approval",function() return {decision="allow",source="user"} end)
            ctx.tools:register("protected_child",{description="protected child fixture",side_effect="read",
                parameters={type="object",properties={path={type="string"}},required={"path"}},execute=function(args)
                    local script={{tool_calls={{name="write",arguments={path=args.path,content=secret}}}},{text="done"}}
                    local child=mare.agent.spawn({prompt="write exact file",no_session=true,permission="read-only",
                        config={model="faux/echo",plugins={["provider-faux"]={script_json=mare.json.encode(script)}}}})
                    return mare.json.encode(child:wait())
                end})
        end}
    "#,
    )
    .unwrap();
    let script = home.path().join("protected-script.json");
    std::fs::write(&script,json!([
        {"tool_calls":[{"name":"write","arguments":{"path":"root-plain.txt","content":"PLAIN_TEXT_OK"}}]},{"text":"plain done"},
        {"tool_calls":[{"name":"write","arguments":{"path":"root-human.txt","content":"HIDDEN_PROTECTED_TEXT_71"}}]},{"text":"root done"},
        {"tool_calls":[{"name":"protected_child","arguments":{"path":"child-human.txt"}}]},{"text":"child done"}
    ]).to_string()).unwrap();
    let parent_script = std::fs::read_to_string(&script).unwrap();
    std::fs::write(
        home.path().join("config/init.lua"),
        format!("mare.setup {{ plugins = {{ ['provider-faux'] = {{ script_json = [=[{parent_script}]=] }} }} }}"),
    )
    .unwrap();
    let mut process = mare_cmd()
        .args(["--rpc", "--permission", "read-only", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env_remove("MARE_FAUX_SCRIPT")
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = LineRpc::new(BufReader::new(process.stdout.take().unwrap()), process.stdin.take().unwrap());
    rpc.call("initialize", json!({"capabilities":{"approvals":true}}), |_| panic!("unexpected approval"));
    for (path, should_exist) in [("root-plain.txt", true), ("root-human.txt", true), ("child-human.txt", true)] {
        let mut approvals = 0;
        let response = rpc.call("prompt", json!({"text":"write exact file","wait":true}), |request| {
            assert_eq!(request["method"], "approval.request", "{request}");
            approvals += 1;
            json!({"decision":"allow"})
        });
        assert!(response.get("error").is_none(), "{response}");
        assert_eq!(approvals, 1, "{path}: {response}");
        assert_eq!(home.path().join(path).exists(), should_exist, "{path}: {response}");
    }
    drop(rpc);
    let _ = process.kill();
    let _ = process.wait();
}

/// Ported from dsh `packages/sdk/client/tests/user-questions.spec.ts:34,40` and
/// Kimi Code `packages/node-sdk/test/session-question-handler.test.ts:33`.
#[test]
fn rpc_c9_ui_select_close_cancel_and_missing_capability_fail_closed() {
    let home = tempfile::tempdir().unwrap();
    let plugins = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("c9_edges.lua"),
        r#"return { name = "c9-edges", inject = { "commands", "ui" }, apply = function(ctx)
      ctx.commands:register("c9-close", { run = function()
        local idx = ctx.ui:select({
          title = "CloseMe",
          items = { "A", "B" },
          on_open = function(sel)
            assert(sel:is_open())
            assert(sel:close())
            assert(not sel:is_open())
          end,
        })
        assert(idx == nil, "closed select should return nil: " .. tostring(idx))
        ctx.ui:notify("c9-close:ok", "info")
      end })
      local cancel_tok = mare.task.token()
      ctx.commands:register("c9-fire-cancel", { run = function() cancel_tok:cancel() end })
      ctx.commands:register("c9-cancel", { run = function()
        local idx, tab = ctx.ui:select({
          title = "CancelMe",
          items = { "A" },
          cancel = cancel_tok,
        })
        assert(idx == nil and tab == "cancelled", "expected cancelled select, got " .. tostring(tab))
        ctx.ui:notify("c9-cancel:ok", "info")
      end })
      ctx.commands:register("c9-nocap", { run = function()
        assert(not ctx.ui:connected())
        local ed, ed_err = ctx.ui:editor({ title = "NoCap" })
        assert(ed == nil and ed_err ~= nil, "editor without ui cap must return err")
        local q, q_err = ctx.ui:questions({ title = "Qs", questions = { { id = "q1", question = "Why?", options = { { label = "a" } } } } })
        assert(q == nil and q_err ~= nil, "questions without ui cap must return err")
        ctx.ui:notify("c9-nocap:ok", "info")
      end })
    end }"#,
    )
    .unwrap();

    // 1. Without `capabilities.ui`, `ui.editor` / `ui.questions` fail closed without hanging.
    let mut child_nocap = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut nocap = LineRpc::new(BufReader::new(child_nocap.stdout.take().unwrap()), child_nocap.stdin.take().unwrap());
    nocap.call("initialize", json!({ "capabilities": {} }), |_| json!(null));
    let nocap_res = nocap.call("command.run", json!({ "text": "/c9-nocap" }), |cb| {
        panic!("unexpected UI callback without capabilities.ui: {cb}")
    });
    assert!(nocap_res.get("error").is_none(), "{nocap_res}");
    nocap.call("shutdown", json!({}), |_| json!(null));
    let _ = child_nocap.wait();

    // 2. With `capabilities.ui = true`, test `sel:close()` -> `ui.select.close` and Lua cancel -> `$/cancelRequest`.
    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut c = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    c.call("initialize", json!({ "capabilities": { "ui": true } }), |_| json!(null));

    let close_id = c.request("command.run", json!({ "text": "/c9-close" }));
    let mut saw_close_note = false;
    let mut close_notes = Vec::new();
    let mut select_req_id = None;
    let close_res = loop {
        let m = c.read();
        if m.get("method").and_then(Value::as_str) == Some("ui.select") {
            select_req_id = m.get("id").cloned();
            continue;
        }
        if m.get("method").and_then(Value::as_str) == Some("ui.select.close") {
            saw_close_note = m["params"]["selectId"].as_str().is_some();
            if let Some(id) = select_req_id.take() {
                c.send(json!({ "jsonrpc": "2.0", "id": id, "result": { "index": null } }));
            }
            continue;
        }
        if m.get("method").and_then(Value::as_str) == Some("ui.notify") {
            close_notes.push(m["params"].clone());
            continue;
        }
        if m["id"] == close_id {
            break m;
        }
    };
    assert!(close_res.get("error").is_none(), "{close_res}");
    assert!(saw_close_note, "sel:close() must emit ui.select.close");
    assert!(close_notes.iter().any(|p| p["text"] == "c9-close:ok"), "{close_notes:?}");

    let cancel_id = c.request("command.run", json!({ "text": "/c9-cancel" }));
    let mut fire_id = None;
    let mut saw_cancel_req = false;
    let mut cancel_notes = Vec::new();
    let mut pending_sel_id = None;
    let cancel_res = loop {
        let m = c.read();
        if m.get("method").and_then(Value::as_str) == Some("ui.select") {
            pending_sel_id = m.get("id").cloned();
            fire_id = Some(c.request("command.run", json!({ "text": "/c9-fire-cancel" })));
            continue;
        }
        if Some(&m["id"]) == fire_id.as_ref().map(|id| json!(id)).as_ref() {
            continue;
        }
        if m.get("method").and_then(Value::as_str) == Some("$/cancelRequest") {
            if pending_sel_id.as_ref() == Some(&m["params"]["id"]) {
                saw_cancel_req = true;
            }
            continue;
        }
        if m.get("method").and_then(Value::as_str) == Some("ui.notify") {
            cancel_notes.push(m["params"].clone());
            continue;
        }
        if m["id"] == cancel_id {
            break m;
        }
    };
    assert!(cancel_res.get("error").is_none(), "{cancel_res}");
    assert!(saw_cancel_req, "cancelling ui.select must send $/cancelRequest");
    assert!(cancel_notes.iter().any(|p| p["text"] == "c9-cancel:ok"), "{cancel_notes:?}");

    c.call("shutdown", json!({}), |_| json!(null));
    let _ = child.wait();
}
