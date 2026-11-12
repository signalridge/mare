//! Side-request usage records, isolation and fork anchors.

use super::*;

#[tokio::test]
async fn side_usage_is_recorded_with_seven_fields() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "initial reply" }, { "text": "side reply" }])).build().await;
        expose(&h);
        global(&h, "U", h.service_table("usage").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        h.prompt("initial request", json!({})).await.unwrap();
        let (path, _before): (String, String) = eval(
            &h,
            r#"
            local result = L:complete(nil, { purpose = "btw", messages = {
                { role = "user", content = { { type = "text", text = "side request" } } } }, tools = {} })
            assert(result.stop_reason == "stop")
            return S:info(nil).path, mare.json.encode(U:totals(nil))"#,
        )
        .await;
        h.shutdown().await;
        let records: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|entry| entry["type"] == "custom" && entry["kind"] == "usage/side-v1")
            .collect();
        assert_eq!(records.len(), 1, "side usage must be stored once: {records:?}");
        let data = records[0]["data"].as_object().unwrap();
        let mut fields: Vec<_> = data.keys().map(String::as_str).collect();
        fields.sort_unstable();
        assert_eq!(fields, ["at", "id", "model", "provider", "purpose", "subscription", "usage"]);
        assert!(data["at"].as_str().is_some() && data["id"].as_str().is_some(), "{data:?}");
        assert_eq!(
            (data["purpose"].as_str(), data["provider"].as_str(), data["model"].as_str()),
            (Some("btw"), Some("faux"), Some("echo"))
        );
        assert!(records[0].get("id").is_none(), "a side record must not become a tree node");
    })
    .await
}

#[tokio::test]
async fn side_usage_records_follow_the_fork_anchor() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "first answer" }, { "text": "second answer" }])).build().await;
        expose(&h);
        exec(
            &h,
            r#"local info = S:info(nil)
            C:emit("llm/usage", { session_id = info.id, purpose = "btw", provider = "faux", model = "faux/echo",
                usage = { input = 77, output = 3 } })"#,
        )
        .await;
        h.prompt("first question", json!({})).await.unwrap();
        exec(
            &h,
            r#"local info = S:info(nil)
            C:emit("llm/usage", { session_id = info.id, at = info.leaf, purpose = "btw",
                provider = "faux", model = "faux/echo", usage = { input = 111, output = 1 } })"#,
        )
        .await;
        h.prompt("second question", json!({})).await.unwrap();
        let (original, forked): (String, String) = eval(
            &h,
            r#"
            local info = S:info(nil)
            C:emit("llm/usage", { session_id = info.id, at = info.leaf, purpose = "compact",
                provider = "faux", model = "faux/echo", usage = { input = 222, output = 2 } })
            local before
            for _, e in ipairs(S:entries(nil)) do
                local m = e.message
                if m and m.role == "user" and m.content[1].text == "second question" then before = e.id end
            end
            assert(before)
            S:fork(nil, before)
            return info.path, S:info(nil).path"#,
        )
        .await;
        h.shutdown().await;
        let old = std::fs::read_to_string(original).unwrap();
        let fork = std::fs::read_to_string(forked).unwrap();
        assert!(old.contains("\"input\":77") && old.contains("\"input\":111") && old.contains("\"input\":222"));
        assert!(
            fork.contains("\"input\":77") && fork.contains("\"input\":111") && !fork.contains("\"input\":222"),
            "{fork}"
        );
        let entries: Vec<Value> = fork.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let root = entries.iter().find(|e| e["kind"] == "usage/side-v1" && e["data"]["usage"]["input"] == 77).unwrap();
        assert!(root["data"]["at"].is_null());
    })
    .await
}

#[tokio::test]
async fn a_late_side_usage_event_is_not_attributed_to_the_new_session() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "old answer" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "U", h.service_table("usage").unwrap());
        h.prompt("old request", json!({})).await.unwrap();
        exec(
            &h,
            r#"
            local old_id = S:info(nil).id
            S:new(nil)
            C:emit("llm/usage", { session_id = old_id, purpose = "btw", provider = "faux", model = "faux/echo",
                usage = { input = 123, output = 4 } })"#,
        )
        .await;
        let (requests, side, path, warning): (i64, i64, String, String) = eval(
            &h,
            r#"
            local info, totals = S:info(nil), U:totals(nil)
            return totals.requests, totals.side_requests, tostring(info.path), table.concat(N, "\n")"#,
        )
        .await;
        assert_eq!((requests, side), (0, 0), "old usage must not pollute the new session");
        assert_eq!(path, "nil", "late usage must not create a new session log");
        assert!(warning.contains("Usage was not saved and will be lost"), "{warning}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn ephemeral_side_usage_stays_in_memory_without_a_session_file() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).no_session().build().await;
        expose(&h);
        global(&h, "U", h.service_table("usage").unwrap());
        exec(
            &h,
            r#"local info = S:info(nil)
            C:emit("llm/usage", { session_id = info.id, purpose = "btw", provider = "faux", model = "faux/echo",
                usage = { input = 77, output = 3 } })"#,
        )
        .await;
        let (side, path, records): (i64, String, i64) = eval(
            &h,
            r#"
            return U:totals(nil).side_requests, tostring(S:info(nil).path), #S:records(nil, "usage/side-v1")"#,
        )
        .await;
        assert_eq!((side, path.as_str(), records), (1, "nil", 0));
        h.shutdown().await;
        fn jsonl_files(dir: &std::path::Path) -> usize {
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| {
                    let path = entry.path();
                    if path.is_dir() {
                        jsonl_files(&path)
                    } else {
                        usize::from(path.extension().is_some_and(|ext| ext == "jsonl"))
                    }
                })
                .sum()
        }
        assert_eq!(jsonl_files(&env.home.path().join("state/sessions")), 0);
    })
    .await
}

#[tokio::test]
async fn read_only_side_usage_does_not_write_to_the_locked_session() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("locked.jsonl", &[msg("m1", None, "user", "hello")]);
        let before = std::fs::read(&path).unwrap();
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(mare_store::lock_path(&path))
            .unwrap();
        lock.try_lock().unwrap();
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "U", h.service_table("usage").unwrap());
        global(&h, "PATH", path.to_string_lossy().to_string());
        exec(
            &h,
            r#"mare.ui.select = function() return 2 end
            S:load(nil, PATH)
            local info = S:info(nil)
            assert(info.readonly)
            C:emit("llm/usage", { session_id = info.id, purpose = "btw", provider = "faux", model = "faux/echo",
                usage = { input = 77, output = 3 } })"#,
        )
        .await;
        assert_eq!(eval::<i64>(&h, "return U:totals(nil).side_requests").await, 1);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        drop(lock);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn failed_side_usage_write_retries_warns_and_allows_session_exit() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "U", h.service_table("usage").unwrap());
        exec(
            &h,
            r#"CALLS = 0
            local record = S.record
            S.record = function(...) CALLS = CALLS + 1; return record(...) end"#,
        )
        .await;
        let planned: String = eval(&h, "return S:info(nil).planned").await;
        let path = std::path::Path::new(&planned);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(mare_store::lock_path(path))
            .unwrap();
        lock.try_lock().unwrap();
        exec(
            &h,
            r#"local info = S:info(nil)
            C:emit("llm/usage", { session_id = info.id, purpose = "btw", provider = "faux", model = "faux/echo",
                usage = { input = 77, output = 3 } })"#,
        )
        .await;
        let (side, warning, id): (i64, String, String) =
            eval(&h, "return U:totals(nil).side_requests, table.concat(N, '\\n'), S:info(nil).id").await;
        assert_eq!(side, 1, "usage remains visible in memory");
        assert!(warning.contains("Usage was not saved and will be lost"), "{warning}");
        assert_eq!(eval::<i64>(&h, "return CALLS").await, 2, "one retry follows the failed append");
        assert!(!path.exists(), "a failed write must not create a session file");
        exec(&h, "S:new(nil)").await;
        assert_ne!(eval::<String>(&h, "return S:info(nil).id").await, id, "the warning must not block exit");
        drop(lock);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn transient_side_usage_write_failure_retries_once_without_duplicate() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "U", h.service_table("usage").unwrap());
        let (calls, side, path, warning): (i64, i64, String, String) = eval(
            &h,
            r#"
            CALLS = 0
            local record = S.record
            S.record = function(...)
                CALLS = CALLS + 1
                if CALLS == 1 then return nil, "temporary write failure" end
                return record(...)
            end
            local info = S:info(nil)
            C:emit("llm/usage", { session_id = info.id, purpose = "btw", provider = "faux", model = "faux/echo",
                usage = { input = 77, output = 3 } })
            return CALLS, U:totals(nil).side_requests, S:info(nil).path, table.concat(N, "\n")"#,
        )
        .await;
        assert_eq!((calls, side), (2, 1));
        assert!(!warning.contains("Usage was not saved"), "{warning}");
        h.shutdown().await;
        let text = std::fs::read_to_string(path).unwrap();
        let entries: Vec<Value> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        assert_eq!(entries.iter().filter(|e| e["kind"] == "usage/side-v1").count(), 1, "{text}");
    })
    .await
}
