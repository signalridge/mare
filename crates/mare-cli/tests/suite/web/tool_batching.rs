use super::*;

/// web_search and web_fetch only read external data, so the calls of one response run together in
/// one parallel batch, and their results still commit in the model's order.
#[tokio::test]
async fn web_tool_calls_of_one_response_run_in_parallel_and_keep_model_order() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [
                { "name": "web_fetch", "arguments": { "url": "https://a.test/" } },
                { "name": "web_search", "arguments": { "queries": ["q"] } },
                { "name": "web_fetch", "arguments": { "url": "https://b.test/" } }
            ] },
            { "text": "done" }
        ]);
        let h = env
            .host()
            .builtins(&["web"])
            .faux(script)
            .no_session()
            .config(json!({ "plugins": { "web-fetch-http": { "enabled": false } } }))
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"RUNNING, PEAK, ORDER = 0, 0, {}
            local function hold(delay_ms)
                RUNNING = RUNNING + 1; PEAK = math.max(PEAK, RUNNING)
                for _ = 1, 200 do
                    if RUNNING >= 3 then break end
                    mare.task.sleep(10)
                end
                mare.task.sleep(delay_ms) -- later calls finish first
                RUNNING = RUNNING - 1
            end
            local web = C.cordis:get("web")
            web:register_fetch({ provider_id = "fixture", fetch = function(req)
                hold(req.url:find("a.test", 1, true) and 60 or 0)
                return { requested_url = req.url, content = "page-" .. req.url }
            end })
            web:register_search({ provider_id = "fixture", search = function(req)
                hold(30)
                return { data = { { url = "https://found.test/" .. req.queries[1] } } }
            end })
            C.cordis:on("item/completed", function(ev)
                local m = ev.item and ev.item.message
                if m and m.role == "tool_result" then ORDER[#ORDER + 1] = (m.content[1] or {}).text or "" end
            end)"#,
        )
        .await;
        let res = h.prompt("go", json!({})).await.unwrap();
        assert_eq!(res["text"], "done", "{res}");
        let (peak, order): (i64, Vec<String>) = eval(&h, "return PEAK, ORDER").await;
        assert_eq!(peak, 3, "web calls of one response overlap: {order:?}");
        assert_eq!(order.len(), 3, "{order:?}");
        assert!(order[0].contains("page-https://a.test/"), "{order:?}");
        assert!(order[1].contains("https://found.test/q"), "{order:?}");
        assert!(order[2].contains("page-https://b.test/"), "{order:?}");
        h.shutdown().await;
    })
    .await
}
