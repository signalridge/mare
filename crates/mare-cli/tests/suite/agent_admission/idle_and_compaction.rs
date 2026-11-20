use super::*;

#[tokio::test]
async fn idle_admission_reserves_before_spawn_and_never_queues_busy_work() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "accepted" }, { "text": "unexpected" }])).no_session().build().await;
        expose(&h);
        let result_json: String = eval(
            &h,
            r#"
            local info = S:info()
            OWNER = { session_id = info.id, generation = info.generation }
            STARTS = {}; C.cordis:on("turn/started", function(e) STARTS[#STARTS+1] = e end)
            ENDS = {}; C.cordis:on("turn/completed", function(e) ENDS[#ENDS+1] = e end)
            FIRST = A:try_prompt("automatic", OWNER, {source="test"})
            SECOND = A:try_prompt("must never queue", OWNER)
            return mare.json.encode({ first=FIRST, second=SECOND, busy=A:busy() })
        "#,
        )
        .await;
        let result: serde_json::Value = serde_json::from_str(&result_json).unwrap();
        assert_eq!(result["first"]["status"], "started", "{result}");
        assert_eq!(result["second"]["status"], "busy", "{result}");
        assert_eq!(result["busy"], true);
        wait_until(10, "owned turn to finish", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #ENDS == 1").await }
        })
        .await;
        let (start_turn, end_turn, text, count): (String, String, String, usize) =
            eval(&h, "return STARTS[1].turn_id, ENDS[1].turn_id, ENDS[1].text, #A:messages()").await;
        assert_eq!(Some(start_turn.as_str()), result["first"]["turn_id"].as_str());
        assert_eq!(Some(end_turn.as_str()), result["first"]["turn_id"].as_str());
        assert_eq!(text, "accepted");
        assert_eq!(count, 2, "busy work must not enter history");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn idle_admission_fences_generation_and_validates_options_without_side_effects() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "unused" }])).no_session().build().await;
        expose(&h);
        let statuses: Vec<String> = eval(
            &h,
            r#"
            local info = S:info(); local owner = {session_id=info.id,generation=info.generation}
            local a = A:try_prompt("old",{session_id=info.id,generation="old"})
            local b = A:try_prompt(" ",owner)
            local c = A:try_prompt("x",owner,{turn_id="forged"})
            local d = A:try_prompt("x",owner,"bad")
            local e = A:try_prompt("x",owner,{tools={42}})
            local f = A:try_prompt("x",{session_id="wrong",generation=info.generation})
            return {a.status,b.status,c.status,d.status,e.status,f.status}
        "#,
        )
        .await;
        assert_eq!(statuses, ["stale", "rejected", "rejected", "rejected", "rejected", "stale"]);
        assert!(!eval::<bool>(&h, "return A:busy()").await);
        assert_eq!(eval::<usize>(&h, "return #A:messages()").await, 0);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn idle_admission_owned_turn_can_be_cancelled_and_re_admitted_after_settle() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .faux(json!([{ "text": "slow ".repeat(1000), "delay_ms": 10 }, { "text": "recovered" }]))
            .no_session()
            .build()
            .await;
        expose(&h);
        exec(
            &h,
            r#"
            ENDS = {}; STREAM = false
            C.cordis:on("item/delta", function() STREAM = true end)
            C.cordis:on("turn/completed", function(e)
                ENDS[#ENDS + 1] = e
                if #ENDS == 1 then
                    local i = S:info()
                    CANCELLED_ADMISSION = A:try_prompt('cancelled successor', {session_id=i.id, generation=i.generation}).status
                end
            end)
            local info = S:info()
            START = A:try_prompt("run", {session_id=info.id, generation=info.generation})
        "#,
        )
        .await;
        wait_until(10, "stream", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return STREAM").await }
        })
        .await;
        exec(&h, r#"A:cancel({turn_id="wrong"})"#).await;
        assert!(eval::<bool>(&h, "return A:busy()").await);
        exec(&h, r#"A:cancel({turn_id=START.turn_id})"#).await;
        wait_until(10, "cancelled run", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #ENDS >= 1").await }
        })
        .await;
        assert!(eval::<bool>(&h, "return ENDS[1].turn_id == START.turn_id").await);
        assert_eq!(eval::<String>(&h, "return CANCELLED_ADMISSION").await, "rejected");

        let next_status: String = eval(
            &h,
            r#"
            local i = S:info()
            NEXT = A:try_prompt("after cancel", {session_id=i.id, generation=i.generation})
            return NEXT.status
        "#,
        )
        .await;
        assert_eq!(next_status, "started");
        wait_until(10, "recovered run", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #ENDS == 2").await }
        })
        .await;
        assert_eq!(eval::<String>(&h, "return ENDS[2].text").await, "recovered");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn idle_admission_rejects_identity_after_session_replacement() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "unused" }])).no_session().build().await;
        expose(&h);
        exec(&h, "local i=S:info(); OLD={session_id=i.id,generation=i.generation}; S:create()").await;
        let status: String = eval(&h, "return A:try_prompt('old work',OLD).status").await;
        assert_eq!(status, "stale");
        assert!(!eval::<bool>(&h, "return A:busy()").await);
        h.shutdown().await;
    })
    .await
}

#[test]
fn rpc_idle_admission_has_matching_identity_and_busy_results() {
    use std::io::BufReader;
    use std::process::Stdio;
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "slow ".repeat(1000), "delay_ms": 10 }]).to_string()).unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo", "--no-session"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut rpc = RpcClient::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call_raw("initialize", json!({}), |_| json!(null));
    assert!(init["result"]["capabilities"]["methods"].as_array().unwrap().iter().any(|m| m == "prompt.try"));
    let info = rpc.call_raw("session.create", json!({}), |_| json!(null));
    let owner = &info["result"];
    assert!(owner.get("generation").is_none(), "{info}");
    let sub = rpc.call_raw("events.subscribe", json!({ "include": ["turn/*"] }), |_| json!(null));
    let epoch = sub["result"]["session_epoch"].as_str().expect("events.subscribe returns session_epoch");
    let stale = rpc.call_raw(
        "prompt.try",
        json!({"text":"old","sessionId":owner["session_id"],"expected_epoch":"old"}),
        |_| json!(null),
    );
    assert_eq!(stale["result"]["status"], "stale");
    let invalid_opt = rpc.call_raw(
        "prompt.try",
        json!({
            "text": "bad opt",
            "sessionId": owner["session_id"],
            "expected_epoch": epoch,
            "options": { "turnId": "forged" }
        }),
        |_| json!(null),
    );
    assert_eq!(invalid_opt["error"]["code"], -32602, "{invalid_opt}");
    let params = json!({
        "text": "start",
        "sessionId": owner["session_id"],
        "expected_epoch": epoch,
        "options": { "source": "rpc-test", "system": "be brief" }
    });
    let started = rpc.call_raw("prompt.try", params.clone(), |_| json!(null));
    assert_eq!(started["result"]["status"], "started", "{started}");
    assert!(started["result"]["turn_id"].is_string(), "{started}");
    let busy = rpc.call_raw("prompt.try", params, |_| json!(null));
    assert_eq!(busy["result"]["status"], "busy", "{busy}");
    rpc.call_raw("abort", json!({}), |_| json!(null));
    rpc.call_raw("shutdown", json!({}), |_| json!(null));
    assert!(child.wait().unwrap().success());
}

#[tokio::test]
async fn idle_admission_freezes_images_before_async_execution() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "accepted image" }])).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"
            IMAGE_END=nil; C.cordis:on("turn/completed",function(e) IMAGE_END=e end)
            local i=S:info()
            local images={{type="image",data="original",mime="image/png"}}
            local result=A:try_prompt("image input",{session_id=i.id,generation=i.generation},{images=images})
            assert(result.status == "started")
            images[1].data="mutated"
        "#,
        )
        .await;
        wait_until(10, "image run", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return IMAGE_END ~= nil").await }
        })
        .await;
        let data: String = eval(&h, "return A:messages()[1].content[2].data").await;
        assert_eq!(data, "original");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn idle_admission_refuses_readonly_and_poisoned_sessions() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session("locked-admission.jsonl", &[msg("m1", None, "user", "hello")]);
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(mare_store::lock_path(&path))
            .unwrap();
        lock.try_lock().unwrap();
        let h = env.host().faux(json!([{ "text": "unused" }])).build().await;
        expose(&h);
        global(&h, "LOCKED_PATH", path.to_string_lossy().to_string());
        let status: String = eval(
            &h,
            r#"
            mare.ui.connected=function() return true end
            mare.ui.notify=function() end
            mare.ui.set_editor=function() end
            mare.ui.confirm=function() return true end
            mare.ui.select=function() return 2 end
            S:load({ path = LOCKED_PATH })
            local i=S:info(); assert(i.readonly)
            return A:try_prompt("should reject",{session_id=i.id,generation=i.generation}).status
        "#,
        )
        .await;
        assert_eq!(status, "rejected");
        assert!(!eval::<bool>(&h, "return A:busy()").await);
        drop(lock);

        let poisoned_json: String = eval(
            &h,
            r#"
            S:create()
            local i = S:info()
            mare.task.fail_session("disk full")
            -- refused at the published agent's call boundary (raised, the barrier's error) or by
            -- the admission itself (status rejected): either way the provider does not run
            local ok, res = pcall(A.try_prompt, A, "after poison", {session_id=i.id, generation=i.generation})
            if not ok then
                res = { status = "rejected", error = tostring(res) }
            end
            return mare.json.encode(res)
        "#,
        )
        .await;
        let poisoned: serde_json::Value = serde_json::from_str(&poisoned_json).unwrap();
        assert_eq!(poisoned["status"], "rejected", "{poisoned}");
        assert!(poisoned["error"].as_str().unwrap_or("").contains("disk full"), "{poisoned}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn idle_admission_rejects_unsupported_media_in_images_and_content() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "text": "unused" }])).no_session().build().await;
        expose(&h);
        let reply_json: String = eval(
            &h,
            r#"
            local i = S:info()
            local owner = { session_id = i.id, generation = i.generation }
            local vid_img = A:try_prompt("watch", owner, {
                images = { { type = "video", mime = "video/mp4", data = "AAAA" } },
            })
            local vid_content = A:try_prompt("watch", owner, {
                content = { { type = "video", mime = "video/mp4", data = "AAAA" } },
            })
            local aud_img = A:try_prompt("listen", owner, {
                images = { { type = "audio", mime = "audio/wav", data = "AAAA" } },
            })
            return mare.json.encode({ vid_img = vid_img, vid_content = vid_content, aud_img = aud_img })
        "#,
        )
        .await;
        let reply: serde_json::Value = serde_json::from_str(&reply_json).unwrap();
        assert_eq!(reply["vid_img"]["status"], "rejected", "{reply}");
        assert!(reply["vid_img"]["error"].as_str().unwrap_or("").contains("video"), "{reply}");
        assert_eq!(reply["vid_content"]["status"], "rejected", "{reply}");
        assert!(reply["vid_content"]["error"].as_str().unwrap_or("").contains("video"), "{reply}");
        assert_eq!(reply["aud_img"]["status"], "rejected", "{reply}");
        assert!(reply["aud_img"]["error"].as_str().unwrap_or("").contains("audio"), "{reply}");
        h.shutdown().await;
    })
    .await
}

/// TDD (dsh agent.ts:192-225, loop.spec.ts:341-403): manual compaction must be rejected
/// while an agent turn is busy, and agent turns (prompt / try_prompt / continue) must be
/// rejected/blocked while compaction is running.
#[tokio::test]
async fn compaction_and_agent_turn_are_mutually_exclusive() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "auto": false, "keep_recent_tokens": 1, "stages": ["local"] } } });
        let h = env
            .host()
            .faux(json!([
                { "text": "slow turn ".repeat(1000), "delay_ms": 15 },
                { "text": "unused summary" }
            ]))
            .config(cfg.clone())
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());

        // (a) Compaction rejected while an agent turn is busy.
        exec(
            &h,
            r#"
            local msgs = {}
            for i = 1, 4 do
                msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = ("OLD-%d "):format(i) .. string.rep("words ", 200) } } }
                msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "ack" } } }
            end
            A:set_messages(msgs)
            STREAM = false
            ENDS = {}
            C.cordis:on("item/delta", function() STREAM = true end)
            C.cordis:on("turn/completed", function(e) ENDS[#ENDS + 1] = e end)
            local info = S:info()
            OWNER = { session_id = info.id, generation = info.generation }
            START = A:try_prompt("busy turn", OWNER)
            assert(START.status == "started")
        "#,
        )
        .await;
        wait_until(10, "agent stream", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return STREAM").await }
        })
        .await;
        let (compact_ok, compact_err): (bool, String) = eval(
            &h,
            r#"
            local ok, err = K:run()
            return ok == true, tostring(err)
        "#,
        )
        .await;
        assert!(!compact_ok, "compaction must be rejected while agent turn is busy, got ok=true");
        assert!(!compact_err.is_empty(), "expected rejection reason, got: {compact_err}");
        exec(&h, "A:cancel()").await;
        wait_until(10, "aborted turn end", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #ENDS >= 1").await }
        })
        .await;
        h.shutdown().await;
        drop(env);

        // (b) Agent turn rejected/blocked while compaction is running.
        let env2 = TestEnv::new().await;
        let h2 = env2
            .host()
            .faux(json!([
                { "text": "slow summary ".repeat(150), "delay_ms": 15 },
                { "text": "must not run during compact" }
            ]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h2);
        global(&h2, "K", h2.service_table("compact").unwrap());
        exec(
            &h2,
            r#"
            local msgs = {}
            for i = 1, 4 do
                msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = ("OLD-%d "):format(i) .. string.rep("words ", 200) } } }
                msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "ack" } } }
            end
            A:set_messages(msgs)
            COMPACT_STARTED = false
            COMPACT_ENDS = {}
            C.cordis:on("compact/started", function() COMPACT_STARTED = true end)
            C.cordis:on("compact/completed", function(e) COMPACT_ENDS[#COMPACT_ENDS + 1] = e end)
            mare.task.spawn(function() K:run() end)
        "#,
        )
        .await;
        wait_until(10, "compaction started", || {
            let h2 = h2.clone();
            async move { eval::<bool>(&h2, "return COMPACT_STARTED and K:busy()").await }
        })
        .await;
        let blocked_json: String = eval(
            &h2,
            r#"
            local info = S:info()
            local owner = { session_id = info.id, generation = info.generation }
            local try_res = A:try_prompt("during compact", owner)
            local prompt_res = A:prompt("during compact")
            local cont_res = A:continue()
            return mare.json.encode({
                try_res = try_res,
                prompt_res = prompt_res,
                cont_res = cont_res,
                agent_busy = A:busy(),
            })
        "#,
        )
        .await;
        let blocked: serde_json::Value = serde_json::from_str(&blocked_json).unwrap();
        assert_eq!(blocked["try_res"]["status"], "busy", "try_prompt must not start during compaction: {blocked}");
        assert!(
            blocked["prompt_res"]["error"].is_string(),
            "prompt must be rejected during compaction: {blocked}"
        );
        assert!(
            blocked["cont_res"]["error"].is_string(),
            "continue must be rejected during compaction: {blocked}"
        );
        assert_eq!(blocked["agent_busy"], false, "{blocked}");

        wait_until(10, "compaction finished", || {
            let h2 = h2.clone();
            async move { eval::<bool>(&h2, "return #COMPACT_ENDS == 1").await }
        })
        .await;
        h2.shutdown().await;
    })
    .await
}

/// TDD (dsh agent.ts:192-202, loop.spec.ts:353-382): public `agent:abort()` must also cancel
/// an in-progress compaction.
#[tokio::test]
async fn agent_abort_cancels_in_progress_compaction() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "auto": false, "keep_recent_tokens": 1, "stages": ["local"] } } });
        let h = env
            .host()
            .faux(json!([
                { "text": "slow summary ".repeat(1000), "delay_ms": 20 }
            ]))
            .config(cfg)
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        exec(
            &h,
            r#"
            local msgs = {}
            for i = 1, 4 do
                msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = ("OLD-%d "):format(i) .. string.rep("words ", 200) } } }
                msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "ack" } } }
            end
            A:set_messages(msgs)
            COMPACT_STARTED = false
            COMPACT_ENDS = {}
            C.cordis:on("compact/started", function() COMPACT_STARTED = true end)
            C.cordis:on("compact/completed", function(e) COMPACT_ENDS[#COMPACT_ENDS + 1] = e end)
            mare.task.spawn(function()
                COMPACT_OK, COMPACT_ERR, COMPACT_KIND = K:run()
            end)
        "#,
        )
        .await;
        wait_until(10, "compaction started", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return COMPACT_STARTED and K:busy()").await }
        })
        .await;
        exec(&h, "A:cancel()").await;
        wait_until(10, "compaction cancelled", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #COMPACT_ENDS == 1 and not K:busy()").await }
        })
        .await;
        let (ok, kind, cancelled): (bool, Option<String>, bool) = eval(
            &h,
            "return COMPACT_OK == true, COMPACT_KIND, COMPACT_ENDS[1].cancelled == true",
        )
        .await;
        assert!(!ok, "cancelled compaction must not succeed");
        assert_eq!(kind.as_deref(), Some("cancelled"));
        assert!(cancelled, "compact/completed must report cancelled=true");
        h.shutdown().await;
    })
    .await
}

/// TDD: RPC `compact`, `prompt`, `prompt.try`, and `abort` enforce mutual exclusion and
/// compaction cancellation.
#[test]
fn rpc_compact_and_prompt_are_mutually_exclusive_and_abort_cancels_compact() {
    use std::io::BufReader;
    use std::process::Stdio;
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    std::fs::write(
        home.path().join("config/init.lua"),
        r#"
        mare.setup {
            plugins = {
                compact = { auto = false, keep_recent_tokens = 1, recent_user_tokens = 0, stages = { "local" } }
            }
        }
        "#,
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(
        &script,
        json!([
            { "text": "first ".repeat(400) },
            { "text": "second ".repeat(400) },
            { "text": "third ".repeat(400) },
            { "text": "slow turn ".repeat(5000), "delay_ms": 20 },
            { "text": "slow summary ".repeat(5000), "delay_ms": 20 }
        ])
        .to_string(),
    )
    .unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // writes through RpcClient; reads through a bounded reader thread, and the child is killed if
    // the test ends early (panics included)
    let mut lines = TimedLines::spawn(child.stdout.take().unwrap());
    let mut rpc = RpcClient::new(BufReader::new(std::io::empty()), child.stdin.take().unwrap());
    let mut child = KillOnDrop(Some(child));
    // Every message is kept until asked for: a reply or event that arrives while another reply is
    // awaited is never dropped (b11 ADMIT #2: `call`/`wait` discarded them and the test could hang).
    let mut inbox = Inbox::default();
    let id = rpc.request("initialize", json!({}));
    inbox.reply(&mut lines, id);
    let id = rpc.request("session.create", json!({}));
    let info = inbox.reply(&mut lines, id);
    let owner = info["result"].clone();
    let sub_id = rpc.request(
        "events.subscribe",
        json!({ "include": ["item/delta", "turn/completed", "compact/started", "compact/completed"] }),
    );
    let sub_reply = inbox.reply(&mut lines, sub_id);
    let epoch = sub_reply["result"]["session_epoch"].as_str().unwrap().to_string();

    // Build enough history for compaction.
    for text in ["msg 1", "msg 2", "msg 3"] {
        let id = rpc.request("prompt", json!({ "text": text, "wait": true }));
        inbox.reply(&mut lines, id);
    }
    inbox.clear_events();

    // (a) A slow turn (long enough that it cannot end on its own here), then compact -> rejected.
    let id = rpc.request("prompt", json!({ "text": "slow", "wait": false }));
    let started = inbox.reply(&mut lines, id);
    assert_eq!(started["result"]["started"], true, "{started}");
    inbox.event(&mut lines, "item/delta");
    let id = rpc.request("compact", json!({}));
    let compact_while_busy = inbox.reply(&mut lines, id);
    assert!(
        compact_while_busy.get("error").is_some() || compact_while_busy["result"]["ok"] == false,
        "RPC compact must be rejected while agent turn is busy: {compact_while_busy}"
    );
    let id = rpc.request("abort", json!({}));
    inbox.reply(&mut lines, id);
    inbox.event(&mut lines, "turn/completed");

    // (b) & (c) A slow compaction: prompt is rejected, prompt.try reports busy, abort cancels it.
    let compact_id = rpc.request("compact", json!({}));
    inbox.event(&mut lines, "compact/started");
    assert!(inbox.take_reply(compact_id).is_none(), "compact finished before its abort");
    let id = rpc.request("prompt", json!({ "text": "during compact", "wait": false }));
    let prompt_during_compact = inbox.reply(&mut lines, id);
    assert!(
        prompt_during_compact.get("error").is_some(),
        "RPC prompt must be rejected while compaction is running: {prompt_during_compact}"
    );
    assert_eq!(
        (prompt_during_compact["error"]["code"].as_i64(), prompt_during_compact["error"]["data"]["code"].as_str()),
        (Some(-32000), Some("busy")),
        "{prompt_during_compact}"
    );
    let id = rpc.request(
        "prompt.try",
        json!({ "text": "during compact", "sessionId": owner["session_id"], "expected_epoch": epoch }),
    );
    let try_during_compact = inbox.reply(&mut lines, id);
    assert_eq!(
        try_during_compact["result"]["status"], "busy",
        "RPC prompt.try must report busy while compaction is running: {try_during_compact}"
    );
    let abort_id = rpc.request("abort", json!({}));
    // either reply may come first; both are kept
    let abort_res = inbox.reply(&mut lines, abort_id);
    assert_eq!(abort_res["result"]["ok"], true, "{abort_res}");
    let compact_res = inbox.reply(&mut lines, compact_id);
    assert_eq!(compact_res["result"]["ok"], false, "aborted compaction must return ok=false: {compact_res}");

    let id = rpc.request("shutdown", json!({}));
    inbox.reply(&mut lines, id);
    child.exit_ok(std::time::Duration::from_secs(30));
}
