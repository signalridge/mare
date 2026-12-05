//! Remote compaction through the provider, and the local summary as its fallback.

use super::*;

#[tokio::test]
async fn remote_compaction_offloads_input_images_before_sending() {
    local(async {
        // a provider with a compaction endpoint: every input image becomes a durable attachment
        // reference before the request goes out
        let (called, sent, live) = remote_with_image(true).await;
        assert!(called, "the remote request was sent");
        assert!(sent.contains("[Attachment:") && !sent.contains(r#""type":"image""#), "{sent}");
        assert!(live.contains("[Attachment:"), "the completed offload remains after remote fails: {live}");
    })
    .await
}

/// A provider without remote compaction (Anthropic, Google, compat, faux): the remote stage
/// stops before preparing anything — the images stay inline, nothing is sent.
#[tokio::test]
async fn remote_compaction_keeps_images_inline_when_the_provider_has_none() {
    local(async {
        let (called, _, live) = remote_with_image(false).await;
        assert!(!called, "no remote request for an unsupported provider");
        assert!(live.contains(r#""type":"image""#) && !live.contains("[Attachment:"), "{live}");
    })
    .await
}

/// One image turn, compacted with only the remote stage; `supported` stands in for the
/// provider's compaction endpoint. → (compact_remote called, its messages, the context after)
async fn remote_with_image(supported: bool) -> (bool, String, String) {
    let env = TestEnv::new().await;
    let cfg = json!({ "plugins": { "compact": { "stages": ["remote"] } } });
    let h = env.host().builtins(&["compact", "usage"]).faux(json!([])).config(cfg).no_session().build().await;
    expose(&h);
    global(&h, "K", h.service_table("compact").unwrap());
    global(&h, "L", h.service_table("llm").unwrap());
    global(&h, "SUPPORTED", supported);
    let out: (bool, String, String) = eval(
        &h,
        r#"A:set_messages({
             { role = "user", content = {{ type = "image", mime = "image/png", data = mare.crypto.base64_encode("PNG") }} },
             { role = "assistant", content = {{ type = "text", text = "seen" }} },
           })
           if SUPPORTED then
             L.supports_remote_compact = function() return true end
           end
           local called, sent = false, nil
           L.compact_remote = function(_, req)
             called, sent = true, mare.json.encode(req.messages)
             return nil, "server down", "server"
           end
           pcall(K.run, K)
           return called, tostring(sent), mare.json.encode(A:list_messages().data)"#,
    )
    .await;
    h.shutdown().await;
    out
}

fn compact_history() -> &'static str {
    r#"A:set_messages({
        { role = "user", content = { { type = "text", text = "first question" } } },
		{ role = "assistant", content = { { type = "text", text = "first answer " .. string.rep("detail ", 500) } } },
        { role = "user", content = { { type = "text", text = "second question" } } },
        { role = "assistant", content = { { type = "text", text = "second answer" } } },
    })"#
}

const TEXT_SSE: &str = "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"## Summary\\nLOCAL-FALLBACK\"}]}}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n";

async fn openai_host(env: &mut TestEnv, server: &MockServer) -> std::sync::Arc<mare_host::Host> {
    env.set_var("OPENAI_API_KEY", "test-openai");
    let h = env
        .host()
        .builtins(&["compact", "usage"])
        .config(json!({ "model": "openai/gpt-6.1-terra", "plugins": {
            "provider-openai": { "base_url": format!("{}/openai", server.base) },
            "llm": { "retry_base_ms": 1, "retries": 0 },
            "compact": { "keep_recent_tokens": 1 } } }))
        .no_session()
        .build()
        .await;
    expose(&h);
    exec(&h, compact_history()).await;
    global(&h, "K", h.service_table("compact").unwrap());
    h
}

#[tokio::test]
async fn remote_compaction_is_used_when_the_provider_has_it() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let items = json!({ "usage": { "input_tokens": 100, "output_tokens": 7,
            "input_tokens_details": { "cached_tokens": 20, "cache_write_tokens": 10 } }, "output": [
            { "type": "message", "role": "developer", "content": [{ "type": "input_text", "text": "STALE-INSTRUCTIONS" }] },
            { "type": "reasoning", "encrypted_content": "STALE-REASONING" },
            { "type": "function_call", "call_id": "c9", "name": "ls", "arguments": "{}" },
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "second question" }] },
            { "type": "compaction", "encrypted_content": "ENC-COMPACTED" }
        ] });
        server.route("/openai/responses/compact", vec![Resp::status(200, items.to_string())]);
        server.route("/openai/responses", vec![Resp::sse(TEXT_SSE)]);
        let h = openai_host(&mut env, &server).await;
        global(&h, "U", h.service_table("usage").unwrap());
        let (ok, method): (bool, String) =
            eval(&h, "local r = K:run(); return r.status == 'compacted', tostring(A:list_messages().data[1].method)").await;
        assert!(ok);
        assert_eq!(method, "remote");
        assert_eq!(server.count("/openai/responses/compact"), 1);
        let (side, input, output, read, write): (i64, i64, i64, i64, i64) = eval(&h,
            "local u = U:totals(); return u.side_requests, u.input, u.output, u.cache_read, u.cache_write").await;
        assert_eq!((side, input, output, read, write), (1, 70, 7, 20, 10), "reported remote compaction usage");
        // the next request replays the server's compacted history
        h.prompt("third", json!({})).await.unwrap();
        let req = server.requests().into_iter().rev().find(|r| r.path == "/openai/responses").expect("a request");
        assert!(req.body.contains("ENC-COMPACTED"), "{}", req.body);
        assert!(!req.body.contains("first answer"), "compacted turns are not resent");
        // Developer, reasoning, and tool items are dropped from compacted history.
        for stale in ["STALE-INSTRUCTIONS", "STALE-REASONING", "\"c9\""] {
            assert!(!req.body.contains(stale), "{stale} must be filtered out: {}", req.body);
        }
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn invalid_remote_compaction_still_counts_reported_usage() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let response = json!({ "output": [], "usage": { "input_tokens": 90, "output_tokens": 3,
            "input_tokens_details": { "cached_tokens": 20 } } });
        server.route("/openai/responses/compact", vec![Resp::status(200, response.to_string())]);
        let h = openai_host(&mut env, &server).await;
        global(&h, "L", h.service_table("llm").unwrap());
        global(&h, "U", h.service_table("usage").unwrap());
        let (ok, kind, side, input, output, cached): (bool, String, i64, i64, i64, i64) = eval(
            &h,
            r#"
            local result, _, kind = L:compact_remote({ model = L:current(), system = "",
                messages = A:list_messages().data, tools = {} })
            local u = U:totals()
            return result ~= nil, tostring(kind), u.side_requests, u.input, u.output, u.cache_read"#,
        )
        .await;
        assert!(!ok && kind == "invalid");
        assert_eq!((side, input, output, cached), (1, 70, 3, 20));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn local_summary_is_the_fallback_when_remote_compaction_fails() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/openai/responses/compact", vec![Resp::status(500, r#"{"error":{"message":"boom"}}"#)]);
        server.route("/openai/responses", vec![Resp::sse(TEXT_SSE), Resp::sse(TEXT_SSE)]);
        let h = openai_host(&mut env, &server).await;
        let (ok, method, text): (bool, String, String) = eval(
            &h,
            "local r = K:run(); local m = A:list_messages().data; return r.status == 'compacted', tostring(m[1].method), mare.json.encode(m)",
        )
        .await;
        assert!(ok, "the local summary took over");
        assert_eq!(server.count("/openai/responses/compact"), 1, "remote was tried first");
        assert!(text.contains("LOCAL-FALLBACK"), "{text}");
        assert_ne!(method, "remote");
        h.shutdown().await;
    })
    .await
}

/// ... and skips the provider-side stage, which takes no instructions.
#[tokio::test]
async fn a_compact_focus_skips_remote_compaction() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/openai/responses/compact", vec![Resp::status(200, r#"{"output":[]}"#)]);
        server.route("/openai/responses", vec![Resp::sse(TEXT_SSE), Resp::sse(TEXT_SSE)]);
        let h = openai_host(&mut env, &server).await;
        assert!(eval::<bool>(&h, r#"return K:run("FOCUS").status == "compacted""#).await);
        assert_eq!(server.count("/openai/responses/compact"), 0, "remote never sees a focus it would ignore");
        h.shutdown().await;
    })
    .await
}

/// The provider yields while another task edits the same message table. Identity and count
/// remain unchanged, but installing the old response would lose the new content.
#[tokio::test]
async fn remote_compaction_discards_an_async_in_place_history_change() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([]))
            .config(json!({ "plugins": { "compact": { "stages": ["remote"] } } }))
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, compact_history()).await;
        let (ok, err, before, after, calls): (bool, String, String, String, i64) = eval(
            &h,
            r#"
            local requested, changed, calls = false, false, 0
            L.supports_remote_compact = function() return true end
            L.compact_remote = function()
                calls = calls + 1
                requested = true
                while not changed do mare.task.sleep(1) end
                return { provider = "openai", model = "test", items = {
                    { type = "compaction", encrypted_content = "STALE-REMOTE" }
                } }
            end
            local expected
            local editor = mare.task.spawn(function()
                while not requested do mare.task.sleep(1) end
                A:messages()[2].content[1].text = "NEW-CONTENT-IN-PLACE"
                expected = mare.json.encode(A:list_messages().data)
                changed = true
            end)
            local ok, err = pcall(K.run, K)
            editor:wait()
            return ok, tostring(err), expected, mare.json.encode(A:list_messages().data), calls
        "#,
        )
        .await;
        assert!(!ok && err.contains("conversation changed during compaction"), "{err}");
        assert_eq!(calls, 1, "the request really ran and yielded to the editor");
        assert_eq!(after, before, "the edited history remains intact");
        assert!(after.contains("NEW-CONTENT-IN-PLACE"));
        assert!(!after.contains("STALE-REMOTE"));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn remote_compaction_rejects_unverifiable_input_before_requesting() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([]))
            .config(json!({ "plugins": { "compact": { "stages": ["remote"] } } }))
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, compact_history()).await;
        let (ok, err, same, after, called): (bool, String, bool, String, bool) = eval(
            &h,
            r#"
            local called = false
            L.supports_remote_compact = function() return true end
            L.compact_remote = function() called = true error("must not request") end
            -- Simulate a failed fingerprint primitive on the conversation snapshot; verification must fail closed.
            local hash = mare.crypto.sha256
            mare.crypto.sha256 = function(input)
                if type(input) == "string" and input:find("first answer", 1, true) then
                    error("fingerprint unavailable")
                end
                return hash(input)
            end
            local original = A:messages()[1]
            local ok, err = pcall(K.run, K)
            local same = A:messages()[1] == original
            mare.crypto.sha256 = hash
            local after = mare.json.encode(A:list_messages().data)
            return ok, tostring(err), same, after, called
        "#,
        )
        .await;
        assert!(!ok && err.contains("cannot verify the conversation"), "{err}");
        assert!(!called);
        assert!(same, "the original message table remains live");
        assert!(after.contains("first answer"));
        h.shutdown().await;
    })
    .await
}

/// Exercise the production session writer after the remote result's first stability check.
/// The gate is before append_compaction enters its staging/commit boundary, so the journal
/// must reject the obsolete summary as well as preserving the edited live message.
#[tokio::test]
async fn remote_compaction_revalidates_after_the_session_commit_call_yields() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["compact", "usage"])
            .faux(json!([]))
            .config(json!({"plugins":{"compact":{"stages":["remote"]}}}))
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        global(&h, "L", h.service_table("llm").unwrap());
        exec(&h, compact_history()).await;
        let (accepted, error, live, summaries, path): (bool, String, String, i64, String) = eval(
            &h,
            r#"
            local messages=A:messages()
            A:set_messages({})
            for _,message in ipairs(messages) do A:append(message) end
            assert(S:info().path, 'production session file must be open')
            L.supports_remote_compact=function() return true end
            L.compact_remote=function() return {provider='openai',model='test',items={
                {type='compaction',encrypted_content='STALE-SESSION-SUMMARY'}
            }} end
            local entered_tx,entered_rx=mare.task.channel()
            local release_tx,release_rx=mare.task.channel()
            local original=S.append_compaction
            S.append_compaction=function(...)
                entered_tx:send(true)
                release_rx:recv()
                return original(...)
            end
            local result_tx,result_rx=mare.task.channel()
            local task=mare.task.spawn(function() result_tx:send(table.pack(pcall(K.run, K))) end)
            entered_rx:recv()
            A:messages()[2].content[1].text='EDITED-AFTER-INITIAL-VALIDATION'
            release_tx:send(true)
            local result=result_rx:recv()
            task:wait()
            S.append_compaction=original
            local summaries=0
            for _,entry in ipairs(S:entries()) do if entry.type=='compaction' then summaries=summaries+1 end end
            return result[1]==true,tostring(result[2]),mare.json.encode(A:list_messages().data),summaries,S:info().path
        "#,
        )
        .await;
        assert!(!accepted, "obsolete summary was accepted");
        assert!(error.contains("stale") || error.contains("changed"), "{error}");
        assert!(live.contains("EDITED-AFTER-INITIAL-VALIDATION"), "{live}");
        assert!(!live.contains("STALE-SESSION-SUMMARY"), "{live}");
        assert_eq!(summaries, 0, "a refused summary must not enter the durable journal");
        let journal = std::fs::read_to_string(path).unwrap();
        for line in journal.lines() {
            let entry: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_ne!(entry["type"], "compaction", "a refused summary reached the session file");
        }
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn remote_compaction_rejects_missing_compaction_type_and_gates_model_and_ciphertext_on_replay() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let bad_items = json!({
            "output": [{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "just user" }] }]
        });
        server.route("/openai/responses/compact", vec![Resp::status(200, bad_items.to_string())]);
        server.route("/openai/responses", vec![Resp::sse(TEXT_SSE), Resp::sse(TEXT_SSE)]);
        let h = openai_host(&mut env, &server).await;
        let (ok_bad, err_bad, all_msgs): (bool, String, String) = eval(
            &h,
            "local ok, err = pcall(K.run, K); return ok and type(err) == 'table' and err.status == 'compacted', mare.json.encode(err), mare.json.encode(A:list_messages().data)",
        )
        .await;
        assert!(ok_bad, "remote rejection falls back to local cleanly: err={err_bad}, msgs={all_msgs}");
        assert!(all_msgs.contains("\"method\":\"local\"") && all_msgs.contains("LOCAL-FALLBACK"), "missing type=='compaction' must reject remote item and fall back to local: {all_msgs}");

        exec(
            &h,
            r#"
            A:set_messages({
                {
                    role = "user",
                    compaction = true,
                    content = { { type = "text", text = "PORTABLE-FALLBACK-TEXT" } },
                    remote = {
                        provider_id = "openai",
                        model_id = "other-openai-model",
                        items = { { type = "compaction", encrypted_content = "SHOULD-NOT-REPLAY-MODEL-MISMATCH" } },
                    },
                },
            })
            "#,
        )
        .await;
        h.prompt("next1", json!({})).await.unwrap();
        let reqs = server.requests();
        let body1 = &reqs.iter().rev().find(|r| r.path == "/openai/responses").unwrap().body;
        assert!(!body1.contains("SHOULD-NOT-REPLAY-MODEL-MISMATCH"), "wrong model must not replay remote.items: {body1}");
        assert!(body1.contains("PORTABLE-FALLBACK-TEXT"), "must fall back to portable text summary: {body1}");

        exec(
            &h,
            r#"
            A:set_messages({
                {
                    role = "user",
                    compaction = true,
                    content = { { type = "text", text = "PORTABLE-HUGE-CIPHERTEXT" } },
                    remote = {
                        provider_id = "openai",
                        model_id = "gpt-6.1-terra",
                        items = { { type = "compaction", encrypted_content = string.rep("A", 9500001) } },
                    },
                },
            })
            "#,
        )
        .await;
        h.prompt("next2", json!({})).await.unwrap();
        let reqs2 = server.requests();
        let body2 = &reqs2.iter().rev().find(|r| r.path == "/openai/responses").unwrap().body;
        assert!(body2.contains("PORTABLE-HUGE-CIPHERTEXT"), "oversized ciphertext must fall back to portable text: {body2}");
        h.shutdown().await;
    })
    .await
}

/// Remote compaction falls back to local summary ONLY on unsupported/server/transport/invalid;
/// auth, rate_limit, and payload_too_large stop compaction and report an error.
#[tokio::test]
async fn remote_compaction_only_falls_back_on_allowlisted_error_kinds() {
    local(async {
        for (status, label) in [(401u16, "auth"), (429, "rate_limit"), (413, "payload_too_large")] {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            server.route("/openai/responses/compact", vec![Resp::status(status, format!(r#"{{"error":"{label}"}}"#))]);
            server.route("/openai/responses", vec![Resp::sse(TEXT_SSE)]);
            let h = openai_host(&mut env, &server).await;
            let (ok, err, msgs): (bool, String, String) = eval(
                &h,
                "local ok, err = pcall(K.run, K); return ok and type(err) == 'table' and err.status == 'compacted', mare.json.encode(err), mare.json.encode(A:list_messages().data)",
            )
            .await;
            assert!(!ok, "remote {status} ({label}) must stop compaction instead of falling back: err={err}, msgs={msgs}");
            let local_hits = server.requests().iter().filter(|r| r.path == "/openai/responses").count();
            assert_eq!(local_hits, 0, "local summary must not run after remote {status} ({label})");
            assert!(!msgs.contains("LOCAL-FALLBACK"), "local summary must not commit after remote {status} ({label}): {msgs}");
            h.shutdown().await;
        }

        // Allowlisted kinds (server=500, invalid=400) MUST still fall back to local summary.
        for (status, label) in [(500u16, "server"), (400, "invalid")] {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            server.route("/openai/responses/compact", vec![Resp::status(status, format!(r#"{{"error":"{label}"}}"#))]);
            server.route("/openai/responses", vec![Resp::sse(TEXT_SSE)]);
            let h = openai_host(&mut env, &server).await;
            let (ok, err, msgs): (bool, String, String) = eval(
                &h,
                "local ok, err = pcall(K.run, K); return ok and type(err) == 'table' and err.status == 'compacted', mare.json.encode(err), mare.json.encode(A:list_messages().data)",
            )
            .await;
            assert!(ok, "remote {status} ({label}) must fall back to local summary: err={err}");
            assert!(msgs.contains("LOCAL-FALLBACK"), "expected local fallback for remote {status} ({label}): {msgs}");
            h.shutdown().await;
        }
    })
    .await
}

/// Issue #307: `/responses/compact` must have a finite default timeout, bound stalled response
/// headers so local compaction fallback runs, and preserve explicit overrides and cancellation.
#[tokio::test]
async fn remote_compaction_bounds_stalled_headers_and_falls_back_preserving_overrides_and_cancel() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncReadExt;

    local(async {
        // Local TCP listener that reads the HTTP request and holds the connection open without
        // ever sending response headers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stalled_port = listener.local_addr().unwrap().port();
        let stalled_hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = stalled_hits.clone();
        let held = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let held_srv = held.clone();
        let srv_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let held_srv = held_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    held_srv.lock().await.push(sock);
                });
            }
        });

        // Part A: default config (no explicit compact_timeout_ms) must pass a finite timeout_ms.
        {
            let mut env = TestEnv::new().await;
            env.set_var("OPENAI_API_KEY", "test-openai");
            let server = MockServer::start().await;
            let h = openai_host(&mut env, &server).await;
            global(&h, "L", h.service_table("llm").unwrap());
            let (seen_timeout, seen_header_timeout): (Option<i64>, Option<i64>) = eval(
                &h,
                r#"
                local orig = mare.http.request
                local got_t, got_h
                mare.http.request = function(opts)
                    got_t, got_h = opts.timeout_ms, opts.header_timeout_ms
                    error("probe_stop")
                end
                local ok, err = pcall(function()
                    L:compact_remote({
                        model = L:current(),
                        system = "",
                        messages = A:list_messages().data,
                        tools = {},
                    })
                end)
                mare.http.request = orig
                return got_t, got_h
                "#,
            )
            .await;
            assert!(
                seen_timeout.is_some_and(|ms| ms > 0) || seen_header_timeout.is_some_and(|ms| ms > 0),
                "default /responses/compact must pass a finite timeout_ms or header_timeout_ms, got timeout_ms={seen_timeout:?}, header_timeout_ms={seen_header_timeout:?}"
            );

            // An explicit longer header_timeout_ms (without explicit timeout_ms or compact_timeout_ms)
            // must NOT be cut short by the 300000ms default total timeout.
            let (long_t, long_h): (Option<i64>, Option<i64>) = eval(
                &h,
                r#"
                local orig = mare.http.request
                local got_t, got_h
                mare.http.request = function(opts)
                    got_t, got_h = opts.timeout_ms, opts.header_timeout_ms
                    error("probe_stop")
                end
                pcall(function()
                    L:compact_remote({
                        model = L:current(),
                        system = "",
                        messages = A:list_messages().data,
                        tools = {},
                        header_timeout_ms = 600000,
                    })
                end)
                mare.http.request = orig
                return got_t, got_h
                "#,
            )
            .await;
            assert_eq!(long_h, Some(600000), "explicit header_timeout_ms must be preserved");
            assert!(
                long_t.is_none() || long_t.is_some_and(|ms| ms >= 600000),
                "default total timeout must not cut off explicit longer header_timeout_ms=600000: timeout_ms={long_t:?}"
            );
            h.shutdown().await;
        }

        // Part B: stalled response headers hit the bounded timeout and fall back to local summary.
        {
            let mut env = TestEnv::new().await;
            env.set_var("OPENAI_API_KEY", "test-openai");
            let server = MockServer::start().await;
            server.route("/openai/responses", vec![Resp::sse(TEXT_SSE), Resp::sse(TEXT_SSE)]);
            let h = env
                .host()
                .builtins(&["compact", "usage"])
                .config(json!({ "model": "openai/gpt-6.1-terra", "plugins": {
                    "provider-openai": {
                        "base_url": format!("{}/openai", server.base),
                        "compact_timeout_ms": 120
                    },
                    "llm": { "retry_base_ms": 1, "retries": 0 },
                    "compact": { "keep_recent_tokens": 1 } } }))
                .no_session()
                .build()
                .await;
            expose(&h);
            exec(&h, compact_history()).await;
            global(&h, "K", h.service_table("compact").unwrap());
            global(&h, "STALLED_COMPACT_URL", format!("http://127.0.0.1:{stalled_port}/openai/responses/compact"));
            exec(
                &h,
                r#"
                C.cordis:on("provider/request", function(w, ev)
                    if w.compact then w.url = STALLED_COMPACT_URL end
                    return ev.next()
                end)
                "#,
            )
            .await;
            let started = std::time::Instant::now();
            let (ok, method, msgs): (bool, String, String) = eval(
                &h,
                "local r = K:run(); local m = A:list_messages().data; return r.status == 'compacted', tostring(m[1].method), mare.json.encode(m)",
            )
            .await;
            let elapsed = started.elapsed();
            assert!(ok, "stalled remote compaction must fall back to local summary");
            assert_ne!(method, "remote");
            assert!(msgs.contains("LOCAL-FALLBACK"), "{msgs}");
            assert!(elapsed < std::time::Duration::from_secs(3), "expected bounded timeout, took {elapsed:?}");
            assert_eq!(stalled_hits.load(Ordering::SeqCst), 1);
            h.shutdown().await;
        }

        // Part C: explicit wire.timeout_ms and req.header_timeout_ms overrides + cancellation work.
        {
            let mut env = TestEnv::new().await;
            env.set_var("OPENAI_API_KEY", "test-openai");
            let server = MockServer::start().await;
            let h = env
                .host()
                .builtins(&["compact", "usage"])
                .config(json!({ "model": "openai/gpt-6.1-terra", "plugins": {
                    "provider-openai": {
                        "base_url": format!("{}/openai", server.base),
                        "compact_timeout_ms": 60000
                    },
                    "llm": { "retry_base_ms": 1, "retries": 0 },
                    "compact": { "keep_recent_tokens": 1 } } }))
                .no_session()
                .build()
                .await;
            expose(&h);
            exec(&h, compact_history()).await;
            global(&h, "L", h.service_table("llm").unwrap());
            global(&h, "STALLED_COMPACT_URL", format!("http://127.0.0.1:{stalled_port}/openai/responses/compact"));
            exec(
                &h,
                r#"
                HOOK_TIMEOUT = 90
                C.cordis:on("provider/request", function(w, ev)
                    if w.compact then
                        w.url = STALLED_COMPACT_URL
                        if HOOK_TIMEOUT then w.timeout_ms = HOOK_TIMEOUT end
                    end
                    return ev.next()
                end)
                "#,
            )
            .await;
            // Override via wire.timeout_ms beats the 60s config value.
            let started = std::time::Instant::now();
            let (is_nil, kind): (bool, String) = eval(
                &h,
                r#"
                local res, _, kind = L:compact_remote({
                    model = L:current(), system = "", messages = A:list_messages().data, tools = {},
                })
                return res == nil, tostring(kind)
                "#,
            )
            .await;
            assert!(is_nil && kind == "transport", "expected transport timeout, got kind={kind}");
            assert!(started.elapsed() < std::time::Duration::from_secs(2));

            // Explicit req.header_timeout_ms override also beats the 60s config value.
            let started = std::time::Instant::now();
            let (is_nil_hdr, kind_hdr): (bool, String) = eval(
                &h,
                r#"
                HOOK_TIMEOUT = nil
                local res, _, kind = L:compact_remote({
                    model = L:current(), system = "", messages = A:list_messages().data, tools = {},
                    header_timeout_ms = 80,
                })
                return res == nil, tostring(kind)
                "#,
            )
            .await;
            assert!(is_nil_hdr && kind_hdr == "transport", "expected header timeout transport error, got kind={kind_hdr}");
            assert!(started.elapsed() < std::time::Duration::from_secs(2));

            // Cancellation stops promptly even with a 60s timeout.
            let started = std::time::Instant::now();
            let (is_nil, kind): (bool, String) = eval(
                &h,
                r#"
                HOOK_TIMEOUT = nil
                local tok = mare.task.token()
                local c = mare.task.spawn(function()
                    mare.task.sleep(60)
                    tok:cancel()
                end)
                local res, _, kind = L:compact_remote({
                    model = L:current(), system = "", messages = A:list_messages().data, tools = {}, cancel = tok,
                })
                c:wait()
                return res == nil, tostring(kind)
                "#,
            )
            .await;
            assert!(is_nil && kind == "cancelled", "expected cancelled, got kind={kind}");
            assert!(started.elapsed() < std::time::Duration::from_secs(2));
            h.shutdown().await;
        }

        srv_task.abort();
    })
    .await
}

#[tokio::test]
async fn repro_199_responses_compact_respects_body_limit_and_recheck_on_401_retry() {
    local(async {
        // 1. Non-integer float max_request_body_bytes is rejected by provider validation.
        {
            let env_bad = TestEnv::new().await;
            let server_bad = MockServer::start().await;
            let h_bad = env_bad
                .host()
                .builtins(&["compact"])
                .config(json!({
                    "providers": {
                        "gw": {
                            "wire": "openai-responses",
                            "base_url": format!("{}/openai", server_bad.base),
                            "api_key": "test-key",
                            "max_request_body_bytes": 2048.5,
                            "models": [{ "model_id": "m1", "context_window": 128000, "max_output": 4096 }]
                        }
                    }
                }))
                .no_session()
                .build()
                .await;
            expose(&h_bad);
            let has_float_problem: bool =
                eval(&h_bad, "local p = C.cordis:get('llm'):provider('gw'); return p == nil").await;
            assert!(has_float_problem, "fractional max_request_body_bytes must be rejected by provider validation");
            h_bad.shutdown().await;
        }

        // 2. Direct /responses/compact preflight rejection sends 0 HTTP requests.
        {
            let mut env = TestEnv::new().await;
            let server = MockServer::start().await;
            server.route("/openai/responses/compact", vec![Resp::status(500, "unexpected")]);
            env.set_var("OPENAI_API_KEY", "test-openai");
            let h = env
                .host()
                .builtins(&["compact", "usage"])
                .config(json!({
                    "model": "openai/gpt-6.1-terra",
                    "providers": {
                        "openai": { "max_request_body_bytes": 256 }
                    },
                    "plugins": {
                        "provider-openai": { "base_url": format!("{}/openai", server.base) },
                        "llm": { "retry_base_ms": 1, "retries": 0 }
                    }
                }))
                .no_session()
                .build()
                .await;
            expose(&h);
            exec(&h, compact_history()).await;
            let (is_nil, err_msg, kind): (bool, String, String) = eval(
                &h,
                r#"
                local llm = C.cordis:get("llm")
                local res, err, kind = llm:compact_remote({
                    model = llm:current(), system = "", messages = A:list_messages().data, tools = {},
                })
                return res == nil, tostring(err), tostring(kind)
                "#,
            )
            .await;
            assert!(
                is_nil && kind == "payload_too_large",
                "expected payload_too_large on /responses/compact, got kind={kind}, err={err_msg}"
            );
            assert!(err_msg.contains("256-byte"), "{err_msg}");
            assert_eq!(server.count("/openai/responses/compact"), 0, "oversized /responses/compact must not send HTTP");
            h.shutdown().await;
        }

        // 3. Rebuilt /responses/compact request after 401 refresh re-checks limit before second send.
        {
            let env_oauth = TestEnv::new().await;
            let server_oauth = MockServer::start().await;
            server_oauth.route(
                "/openai/codex/responses/compact",
                vec![
                    Resp::status(401, r#"{"error":{"message":"expired","code":"invalid_api_key"}}"#),
                    Resp::status(500, "rebuilt oversized request must not be sent"),
                ],
            );
            server_oauth.route(
                "/oauth/token",
                vec![Resp::status(
                    200,
                    json!({
                        "access_token": "new-access-token",
                        "refresh_token": "refresh-tok-2",
                        "expires_in": 3600
                    })
                    .to_string(),
                )],
            );
            let auth_dir = env_oauth.config_dir();
            std::fs::create_dir_all(&auth_dir).unwrap();
            let future_ms = 4_000_000_000_000i64;
            let auth_path = auth_dir.join("auth.json");
            std::fs::write(
                &auth_path,
                json!({
                    "version": 1,
                    "openai-codex": {
                        "type": "oauth",
                        "access": "old-access-token",
                        "refresh": "refresh-tok",
                        "expires": future_ms,
                        "account_id": "acct-1"
                    }
                })
                .to_string(),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&auth_path, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            let h_oauth = env_oauth
                .host()
                .builtins(&["compact", "usage"])
                .config(json!({
                    "model": "openai/gpt-6.1-terra",
                    "providers": {
                        "openai": { "max_request_body_bytes": 1024 }
                    },
                    "plugins": {
                        "provider-openai": {
                            "base_url": format!("{}/openai", server_oauth.base),
                            "codex_base_url": format!("{}/openai", server_oauth.base),
                            "auth_base_url": server_oauth.base
                        },
                        "llm": { "retry_base_ms": 1, "retries": 0 }
                    }
                }))
                .no_session()
                .build()
                .await;
            expose(&h_oauth);
            exec(
                &h_oauth,
                r#"A:set_messages({
                    { role = "user", content = { { type = "text", text = "hi" } } },
                    { role = "assistant", content = { { type = "text", text = "ok" } } },
                })"#,
            )
            .await;
            let (nil2, err2, kind2): (bool, String, String) = eval(
                &h_oauth,
                r#"
                local llm = C.cordis:get("llm")
                local m = llm:current()
                local refreshed = false
                local orig_http = mare.http.request
                mare.http.request = function(opts)
                    local resp = orig_http(opts)
                    if type(opts.url) == "string" and opts.url:find("/oauth/token", 1, true) then
                        refreshed = true
                    end
                    return resp
                end
                C.cordis:on("provider/request", function(wire, next)
                    if refreshed and type(wire) == "table" and type(wire.body) == "table" then
                        wire.body.instructions = string.rep("x", 1500)
                    end
                    return next(wire)
                end)
                local res, err, kind = llm:compact_remote({
                    model = m, system = "", messages = A:list_messages().data, tools = {},
                })
                return res == nil, tostring(err), tostring(kind)
                "#,
            )
            .await;
            assert!(
                nil2 && kind2 == "payload_too_large",
                "rebuilt /responses/compact after 401 must re-check body limit: kind={kind2}, err={err2}"
            );
            assert_eq!(
                server_oauth.count("/openai/codex/responses/compact"),
                1,
                "must only send first compact attempt before 401 rebuild fails limit"
            );
            h_oauth.shutdown().await;
        }
    })
    .await
}

/// Regression (#685): remote compaction responses whose `compaction` item lacks a non-empty
/// string `encrypted_content` must be rejected at `requests.lua`, `compact/stages/remote.lua`,
/// and `provider-openai/wire.lua` replay gating.
#[tokio::test]
async fn remote_compaction_rejects_missing_or_empty_encrypted_content() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        let missing_enc = json!({ "output": [{ "type": "compaction" }] });
        let empty_enc = json!({ "output": [{ "type": "compaction", "encrypted_content": "" }] });
        let ws_enc = json!({ "output": [{ "type": "compaction", "encrypted_content": "   \n" }] });
        let non_str_enc = json!({ "output": [{ "type": "compaction", "encrypted_content": 123 }] });
        server.route(
            "/openai/responses/compact",
            vec![
                Resp::status(200, missing_enc.to_string()),
                Resp::status(200, empty_enc.to_string()),
                Resp::status(200, ws_enc.to_string()),
                Resp::status(200, non_str_enc.to_string()),
            ],
        );
        server.route("/openai/responses", vec![Resp::sse(TEXT_SSE), Resp::sse(TEXT_SSE)]);
        let h = openai_host(&mut env, &server).await;
        global(&h, "L", h.service_table("llm").unwrap());

        for case in ["missing", "empty", "whitespace", "non_string"] {
            let (nil_res, kind): (bool, String) = eval(
                &h,
                r#"
                local res, _, kind = L:compact_remote({
                    model = L:current(), system = "", messages = A:list_messages().data, tools = {},
                })
                return res == nil, tostring(kind)
                "#,
            )
            .await;
            assert!(nil_res && kind == "invalid", "{case} encrypted_content must reject as invalid, got kind={kind}");
        }

        // Direct stage gate: even if a custom/mock provider returns a compaction item without
        // valid encrypted_content, `compact/stages/remote.lua` must reject it without committing
        // remote state (falling back to local when configured).
        let (stage_ok, stage_err, stage_msgs): (bool, String, String) = eval(
            &h,
            r#"
            L.compact_remote = function()
                return { provider_id = "openai", model_id = "gpt-6.1-terra", items = {
                    { type = "compaction", encrypted_content = "" },
                } }
            end
            local ok, err = pcall(K.run, K)
            return ok and type(err) == "table" and err.status == "compacted", mare.json.encode(err), mare.json.encode(A:list_messages().data)
            "#,
        )
        .await;
        assert!(stage_ok, "remote rejection falls back to local cleanly: {stage_err} | {stage_msgs}");
        assert!(
            stage_msgs.contains("\"method\":\"local\"") && !stage_msgs.contains("\"method\":\"remote\""),
            "must reject empty encrypted_content without committing remote compaction: {stage_msgs}"
        );

        // Replay gate (`provider-openai/wire.lua` remote_items_valid): persisted compaction message
        // with empty encrypted_content must fall back to portable text instead of replaying invalid item.
        exec(
            &h,
            r#"
            A:set_messages({
                {
                    role = "user",
                    compaction = true,
                    content = { { type = "text", text = "PORTABLE-EMPTY-CIPHERTEXT" } },
                    remote = {
                        provider_id = "openai",
                        model_id = "gpt-6.1-terra",
                        items = { { type = "compaction", encrypted_content = "" } },
                    },
                },
            })
            "#,
        )
        .await;
        h.prompt("next", json!({})).await.unwrap();
        let req = server.requests().into_iter().rev().find(|r| r.path == "/openai/responses").unwrap();
        assert!(req.body.contains("PORTABLE-EMPTY-CIPHERTEXT"), "empty encrypted_content must fall back to portable text: {}", req.body);
        assert!(!req.body.contains("\"type\":\"compaction\""), "must not replay empty compaction item: {}", req.body);

        h.shutdown().await;
    })
    .await
}
