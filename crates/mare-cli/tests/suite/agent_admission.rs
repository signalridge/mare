//! Public whole-run idle admission: real service, faux provider, session generations, and RPC parity.
use crate::common::*;
use serde_json::json;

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
            STARTS = {}; C.cordis:on("agent/start", function(e) STARTS[#STARTS+1] = e end)
            ENDS = {}; C.cordis:on("agent/end", function(e) ENDS[#ENDS+1] = e end)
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
            C.cordis:on("agent/stream", function() STREAM = true end)
            C.cordis:on("agent/end", function(e)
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
        exec(&h, r#"C.cordis:get("bus"):emit("frontend/abort-turn", {turn_id="wrong"})"#).await;
        assert!(eval::<bool>(&h, "return A:busy()").await);
        exec(&h, r#"C.cordis:get("bus"):emit("frontend/abort-turn", {turn_id=START.turn_id})"#).await;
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
    let probe_dir = home.path().join("config/plugins/gen-probe");
    std::fs::create_dir_all(&probe_dir).unwrap();
    std::fs::write(
        probe_dir.join("init.lua"),
        format!(
            r#"return {{ name = "gen-probe", inject = {{ "session" }}, apply = function(ctx)
                mare.on("session/changed", function()
                    local info = ctx.session:info()
                    if info and info.generation then
                        mare.fs.write({:?}, info.generation)
                    end
                end)
            end }}"#,
            home.path().join("gen.txt").to_string_lossy()
        ),
    )
    .unwrap();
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
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let init = rpc.call("initialize", json!({}), |_| json!(null));
    assert!(init["result"]["capabilities"]["methods"].as_array().unwrap().iter().any(|m| m == "prompt.try"));
    let info = rpc.call("session.create", json!({}), |_| json!(null));
    let owner = &info["result"];
    let session_gen =
        std::fs::read_to_string(home.path().join("gen.txt")).expect("test plugin wrote current session generation");
    let stale =
        rpc.call("prompt.try", json!({"text":"old","sessionId":owner["session_id"],"generation":"old"}), |_| {
            json!(null)
        });
    assert_eq!(stale["result"]["status"], "stale");
    let invalid_opt = rpc.call(
        "prompt.try",
        json!({
            "text": "bad opt",
            "sessionId": owner["session_id"],
            "generation": session_gen,
            "options": { "turnId": "forged" }
        }),
        |_| json!(null),
    );
    assert_eq!(invalid_opt["error"]["code"], -32602, "{invalid_opt}");
    let params = json!({
        "text": "start",
        "sessionId": owner["session_id"],
        "generation": session_gen,
        "options": { "source": "rpc-test", "system": "be brief" }
    });
    let started = rpc.call("prompt.try", params.clone(), |_| json!(null));
    assert_eq!(started["result"]["status"], "started", "{started}");
    assert!(started["result"]["turn_id"].is_string(), "{started}");
    let busy = rpc.call("prompt.try", params, |_| json!(null));
    assert_eq!(busy["result"]["status"], "busy", "{busy}");
    rpc.call("abort", json!({}), |_| json!(null));
    rpc.call("shutdown", json!({}), |_| json!(null));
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
            IMAGE_END=nil; C.cordis:on("agent/end",function(e) IMAGE_END=e end)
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
        let data: String = eval(&h, "return IMAGE_END.messages[1].content[2].data").await;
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
            C.cordis:on("agent/stream", function() STREAM = true end)
            C.cordis:on("agent/end", function(e) ENDS[#ENDS + 1] = e end)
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
            local ok, res = pcall(K.run, K)
            return ok and res.status == "compacted", tostring(res)
        "#,
        )
        .await;
        assert!(!compact_ok, "compaction must be rejected while agent turn is busy, got ok=true");
        assert!(!compact_err.is_empty(), "expected rejection reason, got: {compact_err}");
        exec(&h, "A:abort()").await;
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
            C.cordis:on("compact/start", function() COMPACT_STARTED = true end)
            C.cordis:on("compact/end", function(e) COMPACT_ENDS[#COMPACT_ENDS + 1] = e end)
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
            C.cordis:on("compact/start", function() COMPACT_STARTED = true end)
            C.cordis:on("compact/end", function(e) COMPACT_ENDS[#COMPACT_ENDS + 1] = e end)
            mare.task.spawn(function()
                local ok, res = pcall(K.run, K)
                COMPACT_OK = ok and res.status == "compacted"
                COMPACT_ERR = not ok and tostring(res) or nil
                COMPACT_KIND = (not ok and type(res) == "table" and res.data) and res.data.kind or nil
            end)
        "#,
        )
        .await;
        wait_until(10, "compaction started", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return COMPACT_STARTED and K:busy()").await }
        })
        .await;
        exec(&h, "A:abort()").await;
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
        assert!(cancelled, "compact/end must report cancelled=true");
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
    let probe_dir = home.path().join("config/plugins/gen-probe");
    std::fs::create_dir_all(&probe_dir).unwrap();
    std::fs::write(
        probe_dir.join("init.lua"),
        format!(
            r#"return {{ name = "gen-probe", inject = {{ "session" }}, apply = function(ctx)
                mare.on("session/changed", function()
                    local info = ctx.session:info()
                    if info and info.generation then
                        mare.fs.write({:?}, info.generation)
                    end
                end)
            end }}"#,
            home.path().join("gen.txt").to_string_lossy()
        ),
    )
    .unwrap();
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
    // writes through LineRpc; reads through a bounded reader thread, and the child is killed if
    // the test ends early (panics included)
    let mut lines = TimedLines::spawn(child.stdout.take().unwrap());
    let mut rpc = LineRpc::new(BufReader::new(std::io::empty()), child.stdin.take().unwrap());
    let mut child = KillOnDrop(Some(child));
    // Every message is kept until asked for: a reply or event that arrives while another reply is
    // awaited is never dropped (b11 ADMIT #2: `call`/`wait` discarded them and the test could hang).
    let mut inbox = Inbox::default();
    let id = rpc.request("initialize", json!({}));
    inbox.reply(&mut lines, id);
    let id = rpc.request(
        "events.subscribe",
        json!({ "include": ["agent/stream", "agent/end", "compact/start", "compact/end"] }),
    );
    inbox.reply(&mut lines, id);
    let id = rpc.request("session.create", json!({}));
    let info = inbox.reply(&mut lines, id);
    let owner = info["result"].clone();
    let owner_gen = std::fs::read_to_string(home.path().join("gen.txt")).unwrap();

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
    inbox.event(&mut lines, "agent/stream");
    let id = rpc.request("compact.run", json!({ "session_id": owner["session_id"] }));
    let compact_while_busy = inbox.reply(&mut lines, id);
    assert_eq!(
        compact_while_busy["error"]["data"]["code"], "compact.not_compacted",
        "RPC compact.run must be rejected while agent turn is busy: {compact_while_busy}"
    );
    let id = rpc.request("abort", json!({}));
    inbox.reply(&mut lines, id);
    inbox.event(&mut lines, "agent/end");

    // (b) & (c) A slow compaction: prompt is rejected, prompt.try reports busy, abort cancels it.
    let compact_id = rpc.request("compact.run", json!({ "session_id": owner["session_id"] }));
    inbox.event(&mut lines, "compact/start");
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
        json!({ "text": "during compact", "sessionId": owner["session_id"], "generation": owner_gen }),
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
    assert_eq!(
        compact_res["error"]["data"]["code"], "compact.not_compacted",
        "aborted compaction must fail with compact.not_compacted: {compact_res}"
    );

    let id = rpc.request("shutdown", json!({}));
    inbox.reply(&mut lines, id);
    child.exit_ok(std::time::Duration::from_secs(30));
}

#[tokio::test]
async fn rpc_compact_cancel_request_releases_busy_and_side_calls() {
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
    let script = home.path().join("faux.json");
    std::fs::write(
        &script,
        json!([
            { "text": "first ".repeat(400) },
            { "text": "second ".repeat(400) },
            { "text": "slow summary 1 ".repeat(400), "delay_ms": 20 },
            { "text": "slow summary 2 ".repeat(400), "delay_ms": 20 },
            { "text": "after cancel" }
        ])
        .to_string(),
    )
    .unwrap();
    let mut child = mare_cmd()
        .args(["--rpc", "--yolo", "--model", "faux/echo"])
        .env("MARE_HOME", home.path())
        .env("MARE_FAUX_SCRIPT", script)
        .current_dir(home.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = TimedLines::spawn(child.stdout.take().unwrap());
    let mut rpc = LineRpc::new(std::io::BufReader::new(std::io::empty()), child.stdin.take().unwrap());
    let mut child = KillOnDrop(Some(child));
    let mut inbox = Inbox::default();
    let id = rpc.request("initialize", json!({}));
    inbox.reply(&mut lines, id);
    let id = rpc.request("events.subscribe", json!({ "include": ["compact/start", "compact/end"] }));
    inbox.reply(&mut lines, id);
    let id = rpc.request("session.create", json!({}));
    let owner = inbox.reply(&mut lines, id)["result"].clone();
    for text in ["msg 1", "msg 2"] {
        let id = rpc.request("prompt", json!({ "text": text, "wait": true }));
        inbox.reply(&mut lines, id);
    }
    inbox.clear_events();

    // 1. Cancel `compact.run { summarize_only = true }` mid-flight via `$/cancelRequest`:
    // the second concurrent `compact.run` proves `S.busy` is active; after cancelling `sum_id`,
    // `S.busy` and `my_token` must both clear so `prompt` and `session.create` succeed cleanly.
    let sum_id = rpc.request(
        "compact.run",
        json!({
            "session_id": owner["session_id"],
            "summarize_only": true,
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "u" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "a" }] }
            ]
        }),
    );
    let concurrent_id = rpc.request("compact.run", json!({ "session_id": owner["session_id"] }));
    let concurrent_res = inbox.reply(&mut lines, concurrent_id);
    assert_eq!(
        concurrent_res["error"]["data"]["code"], "compact.not_compacted",
        "concurrent compact.run must fail while summarize_only is active: {concurrent_res}"
    );
    rpc.send(json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": sum_id } }));
    let sum_res = inbox.reply(&mut lines, sum_id);
    assert!(sum_res.get("error").is_some(), "cancelled summarize_only must return error: {sum_res}");

    // 2. Cancel regular `compact.run` mid-flight via `$/cancelRequest` (verifies `side_calls` `<close>` cleanup).
    let cmp_id = rpc.request("compact.run", json!({ "session_id": owner["session_id"] }));
    inbox.event(&mut lines, "compact/start");
    let concurrent_2 = rpc.request("compact.run", json!({ "session_id": owner["session_id"] }));
    let concurrent_2_res = inbox.reply(&mut lines, concurrent_2);
    assert_eq!(
        concurrent_2_res["error"]["data"]["code"], "compact.not_compacted",
        "concurrent compact.run must fail while regular compaction is active: {concurrent_2_res}"
    );
    rpc.send(json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": cmp_id } }));
    let cmp_res = inbox.reply(&mut lines, cmp_id);
    assert!(cmp_res.get("error").is_some(), "cancelled compact.run must return error: {cmp_res}");

    let id = rpc.request("prompt", json!({ "text": "still alive", "wait": true }));
    let prompt_res = inbox.reply(&mut lines, id);
    assert!(prompt_res.get("error").is_none(), "prompt after cancelled compaction failed: {prompt_res}");

    let id = rpc.request("session.create", json!({}));
    let switch_res = inbox.reply(&mut lines, id);
    assert!(switch_res.get("error").is_none(), "session.create after cancelled compaction failed: {switch_res}");

    let id = rpc.request("shutdown", json!({}));
    inbox.reply(&mut lines, id);
    child.exit_ok(std::time::Duration::from_secs(30));
}

/// Where an Inbox reads its next message from; `deadline` bounds the whole wait.
pub(super) trait Source {
    fn next_msg(&mut self, deadline: std::time::Instant) -> serde_json::Value;
}

/// Lines from a child's stdout through a reader thread. A line that is not JSON fails the test
/// (as `LineRpc::read` does) instead of being skipped.
pub(super) struct TimedLines {
    rx: std::sync::mpsc::Receiver<Result<serde_json::Value, String>>,
}

impl TimedLines {
    pub(super) fn spawn(out: std::process::ChildStdout) -> Self {
        use std::io::BufRead;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                let parsed = serde_json::from_str(&line).map_err(|e| format!("not JSON ({e}): {line}"));
                if tx.send(parsed).is_err() {
                    break;
                }
            }
        });
        Self { rx }
    }
}

impl Source for TimedLines {
    fn next_msg(&mut self, deadline: std::time::Instant) -> serde_json::Value {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match self.rx.recv_timeout(left) {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => panic!("mare wrote a bad RPC line: {e}"),
            Err(e) => panic!("the awaited message never arrived before the deadline ({e})"),
        }
    }
}

/// A scripted stream: the awaited message must be in it, in some order.
impl Source for std::collections::VecDeque<serde_json::Value> {
    fn next_msg(&mut self, _deadline: std::time::Instant) -> serde_json::Value {
        self.pop_front().expect("the scripted stream ended before the awaited message")
    }
}

/// Kills the child if the test ends early (panics included); `exit_ok` checks a clean exit.
pub(super) struct KillOnDrop(pub(super) Option<std::process::Child>);

impl KillOnDrop {
    /// After `shutdown`: the child must exit on its own, successfully, within `limit`.
    pub(super) fn exit_ok(&mut self, limit: std::time::Duration) {
        let child = self.0.as_mut().expect("child already reaped");
        let deadline = std::time::Instant::now() + limit;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "mare exited with {status}");
                self.0 = None;
                return;
            }
            assert!(std::time::Instant::now() < deadline, "mare did not exit within {limit:?} after shutdown");
            // sleep-ok: poll interval on the child's exit; bounded by `deadline`
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Messages read off an RPC connection and not yet asked for (replies by id, events by type).
/// Every wait has one deadline (`limit` from its start), however many other messages arrive.
pub(super) struct Inbox {
    kept: RpcMessageBuffer,
    limit: std::time::Duration,
}

impl Default for Inbox {
    fn default() -> Self {
        Self { kept: RpcMessageBuffer::default(), limit: std::time::Duration::from_secs(60) }
    }
}

impl Inbox {
    fn take_reply(&mut self, id: u64) -> Option<serde_json::Value> {
        self.kept.take_matching(|m| m.get("method").is_none() && m["id"] == id)
    }

    fn take_event(&mut self, ty: &str) -> Option<serde_json::Value> {
        self.kept.take_matching(|m| m["method"] == "event" && m["params"]["type"] == ty)
    }

    fn clear_events(&mut self) {
        self.kept.retain(|m| m["method"] != "event");
    }

    fn wait(
        &mut self,
        src: &mut impl Source,
        what: &str,
        mut take: impl FnMut(&mut Self) -> Option<serde_json::Value>,
    ) -> serde_json::Value {
        let deadline = std::time::Instant::now() + self.limit;
        loop {
            if let Some(m) = take(self) {
                return m;
            }
            assert!(std::time::Instant::now() < deadline, "{what} never arrived within {:?}", self.limit);
            self.kept.ensure_capacity(what);
            self.kept.push(src.next_msg(deadline), what);
        }
    }

    /// The reply to `id`, keeping everything else read meanwhile.
    pub(super) fn reply(&mut self, src: &mut impl Source, id: u64) -> serde_json::Value {
        self.wait(src, &format!("the reply to {id}"), |me| me.take_reply(id))
    }

    /// The next event of type `ty`, keeping everything else read meanwhile.
    pub(super) fn event(&mut self, src: &mut impl Source, ty: &str) -> serde_json::Value {
        self.wait(src, &format!("event {ty}"), |me| me.take_event(ty))
    }
}

/// An endless stream of unrelated events, like a turn that keeps streaming.
struct Chatter;

impl Source for Chatter {
    fn next_msg(&mut self, _deadline: std::time::Instant) -> serde_json::Value {
        json!({ "jsonrpc": "2.0", "method": "event", "params": { "type": "agent/stream" } })
    }
}

/// b25 ADMIT #3: a reply that never comes behind an endless stream of other messages fails at
/// the wait's deadline instead of re-arming forever.
#[test]
#[should_panic(expected = "never arrived")]
fn inbox_fails_when_the_reply_never_comes_behind_endless_chatter() {
    let mut inbox = Inbox { limit: std::time::Duration::from_millis(50), ..Inbox::default() };
    inbox.reply(&mut Chatter, 1);
}

/// b20 ADMIT #2: both orders the RPC compact test can see — `agent/end` before or after the
/// abort reply, and the cancelled compact reply before or after the abort reply — are served
/// from a scripted stream. A reader that drops what it did not ask for runs the stream dry in the
/// "early" order.
#[test]
fn inbox_keeps_early_events_and_replies_in_either_order() {
    let end = json!({ "jsonrpc": "2.0", "method": "event", "params": { "type": "agent/end" } });
    let abort = json!({ "jsonrpc": "2.0", "id": 7, "result": { "ok": true } });
    let compact = json!({ "jsonrpc": "2.0", "id": 5, "result": { "ok": false } });
    for order in [vec![end.clone(), abort.clone()], vec![abort.clone(), end.clone()]] {
        let mut src: std::collections::VecDeque<_> = order.into();
        let mut inbox = Inbox::default();
        assert_eq!(inbox.reply(&mut src, 7)["result"]["ok"], true);
        assert_eq!(inbox.event(&mut src, "agent/end")["params"]["type"], "agent/end");
    }
    for order in [vec![compact.clone(), abort.clone()], vec![abort.clone(), compact.clone()]] {
        let mut src: std::collections::VecDeque<_> = order.into();
        let mut inbox = Inbox::default();
        assert_eq!(inbox.reply(&mut src, 7)["result"]["ok"], true);
        assert_eq!(inbox.reply(&mut src, 5)["result"]["ok"], false);
    }
}

/// Regression: when a new compaction starts while an old compaction is wrapping up (inside a
/// yielding `compact/end` or `compact/after` listener), the old compaction's `<close>` guard
/// must not clobber the new compaction's `busy()` or `token`.
#[tokio::test]
async fn overlapping_compaction_in_end_listener_is_not_clobbered_by_old_cleanup() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "auto": false, "keep_recent_tokens": 1, "stages": ["local"] } } });
        let h = env
            .host()
            .faux(json!([
                { "text": "first summary" },
                { "text": "slow second summary ".repeat(150), "delay_ms": 20 }
            ]))
            .config(cfg)
            .no_session()
            .build()
            .await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        exec(
            &h,
            r#"
            local function seed_msgs()
                local msgs = {}
                for i = 1, 4 do
                    msgs[#msgs + 1] = { role = "user", content = { { type = "text", text = ("OLD-%d "):format(i) .. string.rep("words ", 200) } } }
                    msgs[#msgs + 1] = { role = "assistant", content = { { type = "text", text = "ack" } } }
                end
                A:set_messages(msgs)
            end
            seed_msgs()
            SECOND_STARTED = false
            SECOND_BUSY_IN_LISTENER = nil
            SECOND_DONE = false
            local seen = 0
            C.cordis:on("compact/end", function()
                seen = seen + 1
                if seen == 1 then
                    seed_msgs()
                    mare.task.spawn(function()
                        local ok, res = pcall(K.run, K)
                        SECOND_OK = ok and res.status == "compacted"
                        SECOND_ERR = not ok and tostring(res) or nil
                        SECOND_KIND = (not ok and type(res) == "table" and res.data) and res.data.kind or nil
                        SECOND_DONE = true
                    end)
                    -- Yield so the second compaction starts and sets S.busy / S.token
                    -- before the first compaction's run() returns and runs its <close> guard.
                    while not SECOND_STARTED do
                        mare.task.sleep(5)
                    end
                    SECOND_BUSY_IN_LISTENER = K:busy()
                end
            end)
            C.cordis:on("compact/start", function()
                if seen == 1 then
                    SECOND_STARTED = true
                end
            end)
            local first_ok, first_res = pcall(K.run, K)
            FIRST_OK = first_ok and first_res.status == "compacted"
        "#,
        )
        .await;
        // First compaction has returned (and its <close> guard has executed);
        // the second compaction must still be busy and cancellable via A:abort().
        let (first_ok, busy_in_listener, still_busy, second_done): (bool, bool, bool, bool) = eval(
            &h,
            "return FIRST_OK == true, SECOND_BUSY_IN_LISTENER == true, K:busy() == true, SECOND_DONE == true",
        )
        .await;
        assert!(first_ok, "first compaction should succeed");
        assert!(busy_in_listener, "second compaction should be busy in listener");
        assert!(!second_done, "second compaction should still be running");
        assert!(still_busy, "old compaction cleanup must not clear new compaction's busy()");

        exec(&h, "A:abort()").await;
        wait_until(10, "second compaction cancelled", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return SECOND_DONE and not K:busy()").await }
        })
        .await;
        assert_eq!(eval::<Option<String>>(&h, "return SECOND_KIND").await.as_deref(), Some("cancelled"));
        h.shutdown().await;
    })
    .await
}

/// Regression (必修 ②): cancelling during `compact/before` must stop before any pruning/stage
/// runs and must leave tool results unpruned.
#[tokio::test]
async fn cancel_during_compact_before_hook_skips_pruning_and_stages() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({
            "plugins": {
                "compact": {
                    "auto": false,
                    "stages": ["prune", "local"],
                    "prune_protect_tokens": 0,
                    "prune_min_saving_tokens": 1,
                    "prune_tool_result_chars": 50,
                    "prune_head_chars": 10,
                    "prune_tail_chars": 10,
                    "keep_recent_tokens": 1
                }
            }
        });
        let h = env.host().faux(json!([{ "text": "unused" }])).config(cfg).no_session().build().await;
        expose(&h);
        global(&h, "K", h.service_table("compact").unwrap());
        exec(
            &h,
            r#"
            local big = string.rep("PRUNABLE ", 300)
            A:set_messages({
                { role = "user", content = { { type = "text", text = "read" } } },
                { role = "assistant", content = { { type = "tool_call", id = "c1", name = "read", arguments = { path = "x" } } } },
                { role = "tool_result", tool_call_id = "c1", tool_name = "read", content = { { type = "text", text = big } } },
                { role = "assistant", content = { { type = "text", text = "done" } } },
                { role = "user", content = { { type = "text", text = "next" } } },
                { role = "assistant", content = { { type = "text", text = "ok" } } },
            })
            STAGES_RAN = 0
            ENDS = {}
            C.cordis:on("compact/before", function()
                K:cancel()
            end)
            C.cordis:on("compact/stage", function()
                STAGES_RAN = STAGES_RAN + 1
            end)
            C.cordis:on("compact/end", function(e)
                ENDS[#ENDS + 1] = e
            end)
            local ok, res = pcall(K.run, K)
            OK = ok and res.status == "compacted"
            ERR = not ok and tostring(res) or nil
            KIND = (not ok and type(res) == "table" and res.data) and res.data.kind or nil
        "#,
        )
        .await;
        let (ok, kind, stages_ran, cancelled, encoded): (bool, Option<String>, i64, bool, String) = eval(
            &h,
            "return OK == true, KIND, STAGES_RAN, #ENDS == 1 and ENDS[1].cancelled == true, mare.json.encode(A:messages())",
        )
        .await;
        assert!(!ok);
        assert_eq!(kind.as_deref(), Some("cancelled"));
        assert_eq!(stages_ran, 0, "no compaction stages must run when cancelled in compact/before");
        assert!(cancelled, "compact/end must report cancelled=true");
        assert!(!encoded.contains("tool result middle pruned"), "tool results must not be pruned: {encoded}");
        h.shutdown().await;
    })
    .await
}

/// Regression (必修 ③): `ui/input.lua` `input/submit` during compaction must notify the user and
/// restore the draft instead of silently dropping the message.
#[tokio::test]
async fn ui_input_submit_during_compaction_notifies_and_restores_draft() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "compact": { "auto": false, "keep_recent_tokens": 1, "stages": ["local"] } } });
        let h = env
            .host()
            .faux(json!([{ "text": "slow summary ".repeat(150), "delay_ms": 20 }]))
            .config(cfg)
            .no_session()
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
            NOTIFIED = {}
            RESTORED = {}
            mare.ui.connected = function() return true end
            mare.ui.notify = function(text, level) NOTIFIED[#NOTIFIED + 1] = { text = text, level = level } end
            mare.ui.set_editor = function(text, opts) RESTORED[#RESTORED + 1] = { text = text, opts = opts } end
        "#,
        )
        .await;
        h.kernel.reload(Some("ui")).await.unwrap();
        exec(
            &h,
            r#"
            COMPACT_STARTED = false
            COMPACT_ENDS = {}
            C.cordis:on("compact/start", function() COMPACT_STARTED = true end)
            C.cordis:on("compact/end", function(e) COMPACT_ENDS[#COMPACT_ENDS + 1] = e end)
            mare.task.spawn(function() K:run() end)
        "#,
        )
        .await;
        wait_until(10, "compaction started", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return COMPACT_STARTED and K:busy()").await }
        })
        .await;
        // only the notices the submit causes: a reloaded ui plugin may repeat its startup notices
        // (on the cordis tree the reload re-applies it, permissions-off warning included)
        exec(&h, r#"NOTIFIED = {}; C.cordis:get("bus"):emit("input/submit", { text = "do not drop me" })"#).await;
        wait_until(10, "input rejection notified and draft restored", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #NOTIFIED >= 1 and #RESTORED >= 1").await }
        })
        .await;
        let (notice, draft): (String, String) = eval(&h, "return NOTIFIED[1].text, RESTORED[1].text").await;
        assert!(notice.contains("compaction in progress"), "expected compaction rejection notice, got: {notice}");
        assert_eq!(draft, "do not drop me");

        exec(&h, "A:abort()").await;
        wait_until(10, "compaction cancelled", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #COMPACT_ENDS == 1 and not K:busy()").await }
        })
        .await;
        h.shutdown().await;
    })
    .await
}

/// Regression (`admit-r2` #2): an admitted turn that fails during execution must NOT restore the
/// user's editor draft (only admission rejections restore the draft).
#[tokio::test]
async fn ui_input_execution_failure_does_not_restore_draft() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().faux(json!([{ "error": "upstream model failure" }])).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"
            NOTIFIED = {}
            RESTORED = {}
            AGENT_ENDS = {}
            PROMPT_DONE = false
            local orig_prompt = A.prompt
            A.prompt = function(...)
                local r = orig_prompt(...)
                PROMPT_DONE = true
                return r
            end
            mare.ui.connected = function() return true end
            mare.ui.notify = function(text, level) NOTIFIED[#NOTIFIED + 1] = { text = text, level = level } end
            mare.ui.set_editor = function(text, opts) RESTORED[#RESTORED + 1] = { text = text, opts = opts } end
        "#,
        )
        .await;
        h.kernel.reload(Some("ui")).await.unwrap();
        exec(
            &h,
            r#"
            C.cordis:on("agent/end", function(e) AGENT_ENDS[#AGENT_ENDS + 1] = e end)
            C.cordis:get("bus"):emit("input/submit", { text = "admitted prompt that fails mid-run" })
        "#,
        )
        .await;
        wait_until(10, "submit_prompt coroutine finished", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return PROMPT_DONE and #AGENT_ENDS == 1").await }
        })
        .await;
        let (restored_count, end_err): (i64, Option<String>) = eval(&h, "return #RESTORED, AGENT_ENDS[1].error").await;
        assert!(end_err.is_some(), "expected execution error on agent/end");
        assert_eq!(restored_count, 0, "admitted turn failure must not restore draft");
        h.shutdown().await;
    })
    .await
}

/// Regression (`admit-r3` #1): while a `wait=true` prompt is blocked in `session/commit-ready` on a
/// busy agent, a concurrent retry with the same `requestId` (`wait=false`) must wait for actual
/// admission and must NOT receive a fake `started: true` receipt if policy denies admission.
#[test]
fn rpc_concurrent_retry_during_commit_ready_waits_for_admission_and_reflects_policy_denial() {
    use std::io::{BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());

    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("commit_gate.lua"),
        format!(
            r#"
            return {{
                name = "commit-gate-test",
                inject = {{ "policy" }},
                apply = function(ctx)
                    local gated = false
                    ctx.policy:voter("session/commit-ready", function(ev)
                        if not gated and ev and ev.inbox and ev.inbox.follow then
                            for _, item in ipairs(ev.inbox.follow) do
                                if item.text == "follow" then
                                    gated = true
                                    mare.http.request({{ url = "{url}", timeout_ms = 10000 }})
                                    return {{ decision = "deny", reason = "denied by policy" }}
                                end
                            end
                        end
                        return {{ decision = "allow" }}
                    end)
                end,
            }}
            "#
        ),
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "slow turn ".repeat(300), "delay_ms": 20 }]).to_string()).unwrap();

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
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({}), |_| json!(null));
    rpc.call("events.subscribe", json!({ "include": ["agent/stream", "agent/end"] }), |_| json!(null));
    rpc.call("session.create", json!({}), |_| json!(null));

    // Start an active turn so subsequent prompts enter the busy -> follow_up -> session/commit-ready path.
    let active = rpc.call("prompt", json!({ "text": "active", "wait": false }), |_| json!(null));
    assert_eq!(active["result"]["started"], true, "{active}");
    loop {
        let ev = rpc.read();
        if ev.get("method").and_then(|m| m.as_str()) == Some("event")
            && ev["params"]["type"].as_str() == Some("agent/stream")
        {
            break;
        }
    }

    // Request A (wait=true, requestId="req-policy") enters session/commit-ready and blocks on the HTTP gate.
    let req_a = rpc.request("prompt", json!({ "text": "follow", "wait": true, "requestId": "req-policy" }));
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    // Concurrent retry B (wait=false, same requestId and content) arrives while A is still blocked.
    let req_b = rpc.request("prompt", json!({ "text": "follow", "wait": false, "requestId": "req-policy" }));

    // Ordering barrier instead of a sleep: the server dispatches requests in order on one thread
    // and B reaches A's pending entry without I/O, so once a later request has answered, a wrong
    // early reply for B (especially `started: true`) would already have been written.
    let ping = rpc.request("options.get", json!({}));
    loop {
        let m = rpc.read();
        assert_ne!(m.get("id").and_then(|v| v.as_u64()), Some(req_b), "B replied before A was decided: {m}");
        if m.get("id").and_then(|v| v.as_u64()) == Some(ping) {
            break;
        }
    }
    // Deny A at the policy gate.
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndeny");
    let _ = stream.flush();
    drop(stream);

    let (mut resp_a, mut resp_b) = (None, None);
    while resp_a.is_none() || resp_b.is_none() {
        let m = rpc.read();
        if m.get("id").and_then(|v| v.as_u64()) == Some(req_a) {
            resp_a = Some(m);
        } else if m.get("id").and_then(|v| v.as_u64()) == Some(req_b) {
            resp_b = Some(m);
        }
    }
    let (resp_a, resp_b) = (resp_a.unwrap(), resp_b.unwrap());
    assert!(
        resp_b.get("error").is_some(),
        "concurrent retry B must not receive fake started=true when A is denied: {resp_b}"
    );
    assert!(resp_a.get("error").is_some(), "request A must fail when policy denies: {resp_a}");

    rpc.call("abort", json!({}), |_| json!(null));
    drop(rpc);
    let _ = child.wait();
}

/// Regression (`admit-r3` #2): `wait=false` cancelled via `$/cancelRequest` during `agent/queue`
/// (after durable inbox commit) must still record the idempotent receipt so retrying with the same
/// `requestId` returns `queued: true, duplicate: true` instead of enqueuing a second time.
#[test]
fn rpc_wait_false_cancel_during_agent_queue_preserves_idempotent_receipt() {
    use std::io::{BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());

    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("queue_gate.lua"),
        format!(
            r#"
            return {{
                name = "queue-gate-test",
                apply = function(ctx)
                    ctx:on("agent/queue", function()
                        mare.http.request({{ url = "{url}", timeout_ms = 10000 }})
                    end)
                end,
            }}
            "#
        ),
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(
        &script,
        json!([
            { "text": "slow turn ".repeat(300), "delay_ms": 20 },
            { "text": "queued reply" }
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
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({}), |_| json!(null));
    rpc.call("events.subscribe", json!({ "include": ["agent/stream", "agent/end"] }), |_| json!(null));
    rpc.call("session.create", json!({}), |_| json!(null));

    let active = rpc.call("prompt", json!({ "text": "active", "wait": false }), |_| json!(null));
    assert_eq!(active["result"]["started"], true, "{active}");
    loop {
        let ev = rpc.read();
        if ev.get("method").and_then(|m| m.as_str()) == Some("event")
            && ev["params"]["type"].as_str() == Some("agent/stream")
        {
            break;
        }
    }

    // Request A (wait=false) commits to the inbox and pauses in agent/queue.
    let req_a = rpc.request("prompt", json!({ "text": "follow once", "wait": false, "requestId": "req-queue-cancel" }));
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    // Cancel A while it is in agent/queue (after inbox commit), then release the barrier.
    rpc.notify("$/cancelRequest", json!({ "id": req_a }));
    // The cancel is handled while A is still parked: its own reply arrives before the release.
    let resp_a = rpc.wait(req_a, |_| json!(null));
    assert_eq!(resp_a["error"]["message"], "connection closed", "{resp_a}");
    assert_eq!(
        (resp_a["error"]["code"].as_i64(), resp_a["error"]["data"]["code"].as_str()),
        (Some(-32800), Some("cancelled")),
        "{resp_a}"
    );
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    let _ = stream.flush();
    drop(stream);

    // Retrying with the same requestId must return queued=true, duplicate=true (and not enqueue again).
    let retry =
        rpc.call("prompt", json!({ "text": "follow once", "wait": false, "requestId": "req-queue-cancel" }), |_| {
            json!(null)
        });
    assert_eq!(retry["result"]["queued"], true, "retry must return queued=true: {retry}");
    assert_eq!(retry["result"]["duplicate"], true, "retry must be marked duplicate=true: {retry}");

    rpc.call("abort", json!({}), |_| json!(null));
    drop(rpc);
    let _ = child.wait();
}

/// Regression (`admit-r4` #3): cancelling a `wait=true` RPC request after `claim_prompt`
/// sets `A.busy = true` and before `agent/start` listeners run (paused in the first `agent/start` listener)
/// must not strand `A.busy = true` permanently.
#[test]
fn rpc_cancel_wait_true_before_agent_start_does_not_leak_busy() {
    use std::io::{BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());

    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("hook_gate.lua"),
        format!(
            r#"
            return {{
                name = "hook-gate-start-test",
                apply = function(ctx)
                    local fired = false
                    -- the pause point is this plugin's own agent/start listener, ordered before every other one
                    ctx:on("agent/start", function()
                        if not fired then
                            fired = true
                            mare.http.request({{ url = "{url}", timeout_ms = 10000 }})
                        end
                    end, {{ prepend = true }})
                end,
            }}
            "#
        ),
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(
        &script,
        json!([
            { "text": "first reply" },
            { "text": "second reply" }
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
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({}), |_| json!(null));
    rpc.call("events.subscribe", json!({ "include": ["agent/end"] }), |_| json!(null));
    rpc.call("session.create", json!({}), |_| json!(null));

    // Send wait=true prompt; claim_prompt sets A.busy = true, then the test plugin's first agent/start listener pauses.
    let req_a = rpc.request("prompt", json!({ "text": "first", "wait": true, "requestId": "req-wait-true-cancel" }));
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    // Cancel while paused in the first agent/start listener (before the others run).
    rpc.notify("$/cancelRequest", json!({ "id": req_a }));
    // The cancel is handled while the turn is still parked: A's reply arrives before the release.
    let resp_a = rpc.wait(req_a, |_| json!(null));
    assert_eq!(resp_a["error"]["message"], "connection closed", "{resp_a}");
    assert_eq!(
        (resp_a["error"]["code"].as_i64(), resp_a["error"]["data"]["code"].as_str()),
        (Some(-32800), Some("cancelled")),
        "{resp_a}"
    );

    // Release the barrier.
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    let _ = stream.flush();
    drop(stream);

    // The committed turn runs to its end; then a new prompt must start (not stay stuck busy).
    loop {
        let ev = rpc.read();
        if ev.get("method").and_then(|m| m.as_str()) == Some("event")
            && ev["params"]["type"].as_str() == Some("agent/end")
        {
            break;
        }
    }

    let next = rpc.call("prompt", json!({ "text": "second", "wait": true }), |_| json!(null));
    assert_eq!(next["result"]["started"], true, "subsequent prompt must start cleanly: {next}");
    assert_eq!(next["result"]["queued"], false, "subsequent prompt must not be queued: {next}");

    rpc.call("abort", json!({}), |_| json!(null));
    drop(rpc);
    let _ = child.wait();
}

/// Regression (`admit-r4` #2): `wait=false` cancelled via `$/cancelRequest` while paused in the first `agent/queue` listener
/// for `agent/queue` (after durable inbox commit, before `agent/queue` listener runs) must still
/// record the idempotent receipt so retrying with the same `requestId` returns `queued: true, duplicate: true`.
#[test]
fn rpc_wait_false_cancel_in_hook_start_before_agent_queue_preserves_receipt() {
    use std::io::{BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());

    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("hook_gate_queue.lua"),
        format!(
            r#"
            return {{
                name = "hook-gate-queue-test",
                apply = function(ctx)
                    local fired = false
                    -- the pause point is this plugin's own agent/queue listener, ordered before every other one
                    ctx:on("agent/queue", function()
                        if not fired then
                            fired = true
                            mare.http.request({{ url = "{url}", timeout_ms = 10000 }})
                        end
                    end, {{ prepend = true }})
                end,
            }}
            "#
        ),
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(
        &script,
        json!([
            { "text": "slow turn ".repeat(300), "delay_ms": 20 },
            { "text": "queued reply" }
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
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({}), |_| json!(null));
    rpc.call("events.subscribe", json!({ "include": ["agent/stream", "agent/end"] }), |_| json!(null));
    rpc.call("session.create", json!({}), |_| json!(null));

    let active = rpc.call("prompt", json!({ "text": "active", "wait": false }), |_| json!(null));
    assert_eq!(active["result"]["started"], true, "{active}");
    loop {
        let ev = rpc.read();
        if ev.get("method").and_then(|m| m.as_str()) == Some("event")
            && ev["params"]["type"].as_str() == Some("agent/stream")
        {
            break;
        }
    }

    // Request A (wait=false) commits to the inbox and pauses in the first agent/queue listener.
    let req_a =
        rpc.request("prompt", json!({ "text": "follow once", "wait": false, "requestId": "req-hook-start-cancel" }));
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    // Cancel A while it is paused there (after inbox commit, before the other agent/queue listeners), then release the barrier.
    rpc.notify("$/cancelRequest", json!({ "id": req_a }));
    // The cancel is handled while A is still parked: its own reply arrives before the release.
    let resp_a = rpc.wait(req_a, |_| json!(null));
    assert_eq!(resp_a["error"]["message"], "connection closed", "{resp_a}");
    assert_eq!(
        (resp_a["error"]["code"].as_i64(), resp_a["error"]["data"]["code"].as_str()),
        (Some(-32800), Some("cancelled")),
        "{resp_a}"
    );
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    let _ = stream.flush();
    drop(stream);

    // Retrying with the same requestId must return queued=true, duplicate=true (and not enqueue again).
    let retry = rpc.call(
        "prompt",
        json!({ "text": "follow once", "wait": false, "requestId": "req-hook-start-cancel" }),
        |_| json!(null),
    );
    assert_eq!(retry["result"]["queued"], true, "retry must return queued=true: {retry}");
    assert_eq!(retry["result"]["duplicate"], true, "retry must be marked duplicate=true: {retry}");

    rpc.call("abort", json!({}), |_| json!(null));
    drop(rpc);
    let _ = child.wait();
}

/// Regression (`admit-r4` #1): another request's `agent/start` (or `agent/queue`) must not mark
/// an unrelated unadmitted request as committed or write a forged `started` receipt for it.
#[test]
fn rpc_cross_request_agent_start_does_not_forge_started_receipt() {
    use std::io::{BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::Stdio;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());

    let home = tempfile::tempdir().unwrap();
    let plugins_dir = home.path().join("config/plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("cross_gate.lua"),
        format!(
            r#"
            return {{
                name = "cross-gate-test",
                inject = {{ "policy" }},
                apply = function(ctx)
                    local blocked = false
                    -- the pause point is this plugin's own frontend/prompt listener, ordered before every other one
                    -- frontend/prompt is a bail: returning nothing passes the prompt on unchanged
                    ctx:on("frontend/prompt", function()
                        if not blocked then
                            blocked = true
                            mare.http.request({{ url = "{url}", timeout_ms = 10000 }})
                        end
                    end, {{ prepend = true }})
                    ctx.policy:voter("session/commit-ready", function(ev)
                        if ev and ev.inbox and ev.inbox.follow then
                            for _, item in ipairs(ev.inbox.follow) do
                                if item.text == "req-A" then
                                    return {{ decision = "deny", reason = "denied after B started" }}
                                end
                            end
                        end
                        return {{ decision = "allow" }}
                    end)
                end,
            }}
            "#
        ),
    )
    .unwrap();
    let script = home.path().join("script.json");
    std::fs::write(
        &script,
        json!([
            { "text": "B slow ".repeat(300), "delay_ms": 20 },
            { "text": "unexpected A reply" }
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
    let mut rpc = LineRpc::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    rpc.call("initialize", json!({}), |_| json!(null));
    rpc.call("events.subscribe", json!({ "include": ["agent/stream", "agent/end"] }), |_| json!(null));
    rpc.call("session.create", json!({}), |_| json!(null));

    // Request A (wait=true) pauses in frontend/prompt before admission.
    let req_a = rpc.request("prompt", json!({ "text": "req-A", "wait": true, "requestId": "req-A-cross" }));
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    // While A is waiting in frontend/prompt, request B starts a turn (emitting agent/start).
    let resp_b =
        rpc.call("prompt", json!({ "text": "req-B", "wait": false, "requestId": "req-B-cross" }), |_| json!(null));
    assert_eq!(resp_b["result"]["started"], true, "req-B must succeed: {resp_b}");
    loop {
        let ev = rpc.read();
        if ev.get("method").and_then(|m| m.as_str()) == Some("event")
            && ev["params"]["type"].as_str() == Some("agent/stream")
        {
            break;
        }
    }

    // Release A's frontend/prompt barrier -> A is denied.
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    let _ = stream.flush();
    drop(stream);

    let resp_a = rpc.wait(req_a, |_| json!(null));
    assert!(resp_a.get("error").is_some(), "req-A must be rejected: {resp_a}");

    // Retrying A with the same requestId must NOT return a forged started=true receipt.
    let retry_a =
        rpc.call("prompt", json!({ "text": "req-A", "wait": true, "requestId": "req-A-cross" }), |_| json!(null));
    assert!(
        retry_a.get("error").is_some(),
        "retry of denied req-A must fail, not return forged started receipt: {retry_a}"
    );

    rpc.call("abort", json!({}), |_| json!(null));
    drop(rpc);
    let _ = child.wait();
}
