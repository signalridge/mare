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
            OWNER = { session_id = info.id, session_epoch = info.session_epoch }
            STARTS = {}; C.cordis:on("agent/start", function(e) STARTS[#STARTS+1] = e end)
            ENDS = {}; C.cordis:on("agent/end", function(e) ENDS[#ENDS+1] = e end)
            FIRST = A:prompt("automatic", {when_busy="reject", expected_session=OWNER, source="test"})
            local second_ok, second_err = pcall(A.prompt, A, "must never queue", {when_busy="reject", expected_session=OWNER})
            return mare.json.encode({ first=FIRST, second_ok=second_ok, second_code=type(second_err)=="table" and second_err.code or tostring(second_err), busy=A:get().busy })
        "#,
        )
        .await;
        let result: serde_json::Value = serde_json::from_str(&result_json).unwrap();
        assert_eq!(result["first"]["status"], "started", "{result}");
        assert_eq!(result["second_ok"], false, "{result}");
        assert_eq!(result["second_code"], "busy", "{result}");
        assert_eq!(result["busy"], true);
        wait_until(10, "owned turn to finish", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #ENDS == 1").await }
        })
        .await;
        let (start_turn, end_turn, text, count): (String, String, String, usize) =
            eval(&h, "return STARTS[1].turn_id, ENDS[1].turn_id, ENDS[1].text, #A:list_messages().data").await;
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
            local info = S:info(); local owner = {session_id=info.id,session_epoch=info.session_epoch}
            local ok_a, err_a = pcall(A.prompt, A, "old",{when_busy="reject", expected_session={session_id=info.id,session_epoch="old"}})
            local ok_b = pcall(A.prompt, A, " ", {when_busy="reject", expected_session=owner})
            local ok_c = pcall(A.prompt, A, "x", {when_busy="reject", expected_session=owner, turn_id="forged"})
            local ok_d = pcall(A.prompt, A, "x", "bad")
            local ok_e = pcall(A.prompt, A, "x", {when_busy="reject", expected_session=owner, tools={42}})
            local ok_f, err_f = pcall(A.prompt, A, "x",{when_busy="reject", expected_session={session_id="wrong",session_epoch=info.session_epoch}})
            return {
                (not ok_a and type(err_a) == "table" and err_a.code) or "unexpected",
                ok_b and "accepted" or "rejected",
                ok_c and "accepted" or "rejected",
                ok_d and "accepted" or "rejected",
                ok_e and "accepted" or "rejected",
                (not ok_f and type(err_f) == "table" and err_f.code) or "unexpected",
            }
        "#,
        )
        .await;
        assert_eq!(statuses, ["stale_session", "rejected", "rejected", "rejected", "rejected", "stale_session"]);
        assert!(!eval::<bool>(&h, "return A:get().busy").await);
        assert_eq!(eval::<usize>(&h, "return #A:list_messages().data").await, 0);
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
                    local ok_ca, err_ca = pcall(A.prompt, A, 'cancelled successor', {when_busy="reject", expected_session={session_id=i.id, session_epoch=i.session_epoch}})
                    CANCELLED_ADMISSION = (not ok_ca and type(err_ca) == "table" and err_ca.code) or "unexpected"
                end
            end)
            local info = S:info()
            START = A:prompt("run", {when_busy="reject", expected_session={session_id=info.id, session_epoch=info.session_epoch}})
        "#,
        )
        .await;
        wait_until(10, "stream", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return STREAM").await }
        })
        .await;
        exec(&h, r#"A:cancel({turn_id="wrong"})"#).await;
        assert!(eval::<bool>(&h, "return A:get().busy").await);
        exec(&h, r#"A:cancel({turn_id=START.turn_id})"#).await;
        wait_until(10, "cancelled run", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return #ENDS >= 1").await }
        })
        .await;
        assert!(eval::<bool>(&h, "return ENDS[1].turn_id == START.turn_id").await);
        assert_eq!(eval::<String>(&h, "return CANCELLED_ADMISSION").await, "agent.rejected");

        let next_status: String = eval(
            &h,
            r#"
            local i = S:info()
            NEXT = A:prompt("after cancel", {when_busy="reject", expected_session={session_id=i.id, session_epoch=i.session_epoch}})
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
        exec(&h, "local i=S:info(); OLD={session_id=i.id,session_epoch=i.session_epoch}; S:create()").await;
        let code: String = eval(
            &h,
            "local ok, err = pcall(A.prompt, A, 'old work',{when_busy='reject', expected_session=OLD}); return (not ok and type(err) == 'table' and err.code) or 'unexpected'",
        )
        .await;
        assert_eq!(code, "stale_session");
        assert!(!eval::<bool>(&h, "return A:get().busy").await);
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
    assert!(init["result"]["capabilities"]["methods"].as_array().unwrap().iter().any(|m| m == "agent.prompt"));
    let info = rpc.call("session.create", json!({}), |_| json!(null));
    let owner = &info["result"];
    let sid = owner["session_id"].as_str().unwrap();
    let session_epoch = rpc.call("events.subscribe", json!({}), |_| json!(null))["result"]["session_epoch"]
        .as_str()
        .unwrap()
        .to_string();
    let stale = rpc.call(
        "agent.prompt",
        json!({
            "session_id": sid,
            "input": "old",
            "when_busy": "reject",
            "expected_session": { "session_id": sid, "session_epoch": "old" }
        }),
        |_| json!(null),
    );
    assert_eq!(
        (stale["error"]["code"].as_i64(), stale["error"]["data"]["code"].as_str()),
        (Some(-32000), Some("stale_session")),
        "{stale}"
    );
    let invalid_opt = rpc.call(
        "agent.prompt",
        json!({
            "session_id": sid,
            "input": "bad opt",
            "when_busy": "reject",
            "expected_session": { "session_id": sid, "session_epoch": session_epoch },
            "turn_id": "forged"
        }),
        |_| json!(null),
    );
    assert_eq!(invalid_opt["error"]["code"], -32602, "{invalid_opt}");
    let params = json!({
        "session_id": sid,
        "input": "start",
        "when_busy": "reject",
        "expected_session": { "session_id": sid, "session_epoch": session_epoch },
        "source": "rpc-test",
        "system": "be brief"
    });
    let started = rpc.call("agent.prompt", params.clone(), |_| json!(null));
    assert_eq!(started["result"]["status"], "started", "{started}");
    assert!(started["result"]["turn_id"].is_string(), "{started}");
    let busy = rpc.call("agent.prompt", params, |_| json!(null));
    assert_eq!(
        (busy["error"]["code"].as_i64(), busy["error"]["data"]["code"].as_str()),
        (Some(-32000), Some("busy")),
        "{busy}"
    );
    rpc.call("agent.cancel", json!({ "session_id": sid }), |_| json!(null));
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
            local result=A:submit("image input",{when_busy="reject", expected_session={session_id=i.id,session_epoch=i.session_epoch}, images=images})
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
        let code: String = eval(
            &h,
            r#"
            mare.ui.connected=function() return true end
            mare.ui.notify=function() end
            mare.ui.set_editor=function() end
            mare.ui.confirm=function() return true end
            mare.ui.select=function() return 2 end
            S:load({ path = LOCKED_PATH })
            local i=S:info(); assert(i.readonly)
            local ok_r, err_r = pcall(A.prompt, A, "should reject",{when_busy="reject", expected_session={session_id=i.id,session_epoch=i.session_epoch}})
            return (not ok_r and type(err_r) == "table" and err_r.code) or "unexpected"
        "#,
        )
        .await;
        assert_eq!(code, "agent.rejected");
        assert!(!eval::<bool>(&h, "return A:get().busy").await);
        drop(lock);

        let poisoned_json: String = eval(
            &h,
            r#"
            S:create()
            local i = S:info()
            mare.task.fail_session("disk full")
            local ok, res = pcall(A.prompt, A, "after poison", {when_busy="reject", expected_session={session_id=i.id, session_epoch=i.session_epoch}})
            return mare.json.encode({ ok = ok, error = tostring(res) })
        "#,
        )
        .await;
        let poisoned: serde_json::Value = serde_json::from_str(&poisoned_json).unwrap();
        assert_eq!(poisoned["ok"], false, "{poisoned}");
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
            local owner = { session_id = i.id, session_epoch = i.session_epoch }
            local ok_vid_img, err_vid_img = pcall(A.submit, A, "watch", {
                when_busy = "reject",
                expected_session = owner,
                images = { { type = "video", mime = "video/mp4", data = "AAAA" } },
            })
            local ok_vid_content, err_vid_content = pcall(A.submit, A, "watch", {
                when_busy = "reject",
                expected_session = owner,
                content = { { type = "video", mime = "video/mp4", data = "AAAA" } },
            })
            local ok_aud_img, err_aud_img = pcall(A.submit, A, "listen", {
                when_busy = "reject",
                expected_session = owner,
                images = { { type = "audio", mime = "audio/wav", data = "AAAA" } },
            })
            return mare.json.encode({
                ok_vid_img = ok_vid_img, err_vid_img = tostring(err_vid_img),
                ok_vid_content = ok_vid_content, err_vid_content = tostring(err_vid_content),
                ok_aud_img = ok_aud_img, err_aud_img = tostring(err_aud_img),
            })
        "#,
        )
        .await;
        let reply: serde_json::Value = serde_json::from_str(&reply_json).unwrap();
        assert_eq!(reply["ok_vid_img"], false, "{reply}");
        assert!(reply["err_vid_img"].as_str().unwrap_or("").contains("video"), "{reply}");
        assert_eq!(reply["ok_vid_content"], false, "{reply}");
        assert!(reply["err_vid_content"].as_str().unwrap_or("").contains("video"), "{reply}");
        assert_eq!(reply["ok_aud_img"], false, "{reply}");
        assert!(reply["err_aud_img"].as_str().unwrap_or("").contains("audio"), "{reply}");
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
            OWNER = { session_id = info.id, session_epoch = info.session_epoch }
            START = A:prompt("busy turn", {when_busy="reject", expected_session=OWNER})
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
            local owner = { session_id = info.id, session_epoch = info.session_epoch }
            local ok_try, err_try = pcall(A.prompt, A, "during compact", {when_busy="reject", expected_session=owner})
            local ok_prompt, err_prompt = pcall(A.prompt, A, "during compact")
            local ok_cont, err_cont = pcall(A.continue, A)
            return mare.json.encode({
                ok_try = ok_try,
                try_code = type(err_try) == "table" and err_try.code or tostring(err_try),
                ok_prompt = ok_prompt,
                err_prompt = tostring(err_prompt),
                ok_cont = ok_cont,
                cont_code = type(err_cont) == "table" and err_cont.code or tostring(err_cont),
                agent_busy = A:get().busy,
            })
        "#,
        )
        .await;
        let blocked: serde_json::Value = serde_json::from_str(&blocked_json).unwrap();
        assert_eq!(blocked["ok_try"], false, "{blocked}");
        assert_eq!(blocked["try_code"], "busy", "when_busy=reject must return busy during compaction: {blocked}");
        assert_eq!(blocked["ok_prompt"], false, "prompt must be rejected during compaction: {blocked}");
        assert!(blocked["err_prompt"].as_str().unwrap_or("").contains("compaction"), "{blocked}");
        assert_eq!(blocked["ok_cont"], false, "{blocked}");
        assert_eq!(
            blocked["cont_code"], "busy",
            "continue must report busy during compaction: {blocked}"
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
    let sid = owner["session_id"].as_str().unwrap().to_string();
    let owner_epoch_id = rpc.request("events.subscribe", json!({}));
    let owner_epoch = inbox.reply(&mut lines, owner_epoch_id)["result"]["session_epoch"].as_str().unwrap().to_string();

    // Build enough history for compaction.
    for text in ["msg 1", "msg 2", "msg 3"] {
        let id = rpc.request("agent.prompt", json!({ "session_id": sid, "input": text }));
        let st = inbox.reply(&mut lines, id);
        let wid = rpc.request("agent.wait", json!({ "session_id": sid, "turn_id": st["result"]["turn_id"] }));
        inbox.reply(&mut lines, wid);
    }
    inbox.clear_events();

    // (a) A slow turn (long enough that it cannot end on its own here), then compact -> rejected.
    let id = rpc.request("agent.prompt", json!({ "session_id": sid, "input": "slow" }));
    let started = inbox.reply(&mut lines, id);
    assert_eq!(started["result"]["status"], "started", "{started}");
    inbox.event(&mut lines, "agent/stream");
    let id = rpc.request("compact.run", json!({ "session_id": owner["session_id"] }));
    let compact_while_busy = inbox.reply(&mut lines, id);
    assert_eq!(
        compact_while_busy["error"]["data"]["code"], "compact.not_compacted",
        "RPC compact.run must be rejected while agent turn is busy: {compact_while_busy}"
    );
    let id = rpc.request("agent.cancel", json!({ "session_id": sid }));
    inbox.reply(&mut lines, id);
    inbox.event(&mut lines, "agent/end");

    // (b) & (c) A slow compaction: prompt is rejected, when_busy=reject reports busy, agent.cancel cancels it.
    let compact_id = rpc.request("compact.run", json!({ "session_id": owner["session_id"] }));
    inbox.event(&mut lines, "compact/start");
    assert!(inbox.take_reply(compact_id).is_none(), "compact finished before its abort");
    let id = rpc.request("agent.prompt", json!({ "session_id": sid, "input": "during compact" }));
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
        "agent.prompt",
        json!({
            "session_id": sid,
            "input": "during compact",
            "when_busy": "reject",
            "expected_session": { "session_id": sid, "session_epoch": owner_epoch }
        }),
    );
    let try_during_compact = inbox.reply(&mut lines, id);
    assert_eq!(
        (try_during_compact["error"]["code"].as_i64(), try_during_compact["error"]["data"]["code"].as_str()),
        (Some(-32000), Some("busy")),
        "RPC agent.prompt when_busy=reject must report busy while compaction is running: {try_during_compact}"
    );
    let abort_id = rpc.request("agent.cancel", json!({ "session_id": sid }));
    // either reply may come first; both are kept
    let abort_res = inbox.reply(&mut lines, abort_id);
    assert!(abort_res.get("error").is_none(), "{abort_res}");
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
    let sid = owner["session_id"].as_str().unwrap().to_string();
    for text in ["msg 1", "msg 2"] {
        let id = rpc.request("agent.prompt", json!({ "session_id": sid, "input": text }));
        let st = inbox.reply(&mut lines, id);
        let wid = rpc.request("agent.wait", json!({ "session_id": sid, "turn_id": st["result"]["turn_id"] }));
        inbox.reply(&mut lines, wid);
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

    let id = rpc.request("agent.prompt", json!({ "session_id": sid, "input": "still alive" }));
    let prompt_res = inbox.reply(&mut lines, id);
    assert!(prompt_res.get("error").is_none(), "prompt after cancelled compaction failed: {prompt_res}");
    let wid = rpc.request("agent.wait", json!({ "session_id": sid, "turn_id": prompt_res["result"]["turn_id"] }));
    let wait_res = inbox.reply(&mut lines, wid);
    assert!(wait_res.get("error").is_none(), "wait after cancelled compaction failed: {wait_res}");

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

        exec(&h, "A:cancel()").await;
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
            "return OK == true, KIND, STAGES_RAN, #ENDS == 1 and ENDS[1].cancelled == true, mare.json.encode(A:list_messages().data)",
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

        exec(&h, "A:cancel()").await;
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
            local orig_submit = A.submit
            A.prompt = function(...)
                local r = orig_prompt(...)
                PROMPT_DONE = true
                return r
            end
            A.submit = function(...)
                local r = orig_submit(...)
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
    let s = rpc.call("session.create", json!({}), |_| json!(null));
    let sid = s["result"]["session_id"].as_str().unwrap().to_string();

    // Start an active turn so subsequent prompts enter the busy -> follow_up -> session/commit-ready path.
    let active = rpc.call("agent.prompt", json!({ "session_id": sid, "input": "active" }), |_| json!(null));
    assert_eq!(active["result"]["status"], "started", "{active}");
    loop {
        let ev = rpc.read();
        if ev.get("method").and_then(|m| m.as_str()) == Some("event")
            && ev["params"]["type"].as_str() == Some("agent/stream")
        {
            break;
        }
    }

    // Request A (request_id="req-policy") enters session/commit-ready and blocks on the HTTP gate.
    let req_a =
        rpc.request("agent.prompt", json!({ "session_id": sid, "input": "follow", "request_id": "req-policy" }));
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    // Concurrent retry B (same request_id and content) arrives while A is still blocked.
    let req_b =
        rpc.request("agent.prompt", json!({ "session_id": sid, "input": "follow", "request_id": "req-policy" }));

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

    rpc.call("agent.cancel", json!({ "session_id": sid }), |_| json!(null));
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
    let s = rpc.call("session.create", json!({}), |_| json!(null));
    let sid = s["result"]["session_id"].as_str().unwrap().to_string();

    let active = rpc.call("agent.prompt", json!({ "session_id": sid, "input": "active" }), |_| json!(null));
    assert_eq!(active["result"]["status"], "started", "{active}");
    loop {
        let ev = rpc.read();
        if ev.get("method").and_then(|m| m.as_str()) == Some("event")
            && ev["params"]["type"].as_str() == Some("agent/stream")
        {
            break;
        }
    }

    // Request A commits to the inbox and pauses in agent/queue.
    let req_a = rpc.request(
        "agent.prompt",
        json!({ "session_id": sid, "input": "follow once", "request_id": "req-queue-cancel" }),
    );
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    // Cancel A while it is in agent/queue (after inbox commit): post-commit completion still succeeds and records receipt.
    rpc.notify("$/cancelRequest", json!({ "id": req_a }));
    let barrier = rpc.call("peer.info", json!({}), |_| json!(null));
    assert!(barrier.get("error").is_none(), "{barrier}");
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    let _ = stream.flush();
    drop(stream);
    let resp_a = rpc.wait(req_a, |_| json!(null));
    assert_eq!(resp_a["result"]["status"], "queued", "{resp_a}");
    assert!(resp_a["result"]["input_id"].is_string(), "{resp_a}");

    // Retrying with the same request_id must return status="queued", duplicate=true (and not enqueue again).
    let retry = rpc.call(
        "agent.prompt",
        json!({ "session_id": sid, "input": "follow once", "request_id": "req-queue-cancel" }),
        |_| json!(null),
    );
    assert_eq!(retry["result"]["status"], "queued", "retry must return status=queued: {retry}");
    assert_eq!(retry["result"]["duplicate"], true, "retry must be marked duplicate=true: {retry}");

    rpc.call("agent.cancel", json!({ "session_id": sid }), |_| json!(null));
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
    let s = rpc.call("session.create", json!({}), |_| json!(null));
    let sid = s["result"]["session_id"].as_str().unwrap().to_string();

    // Send agent.prompt; claim_prompt sets A.busy = true, then the test plugin's first agent/start listener pauses.
    // Then wait on the turn via agent.wait and cancel the waiter via $/cancelRequest.
    let started = rpc.call(
        "agent.prompt",
        json!({ "session_id": sid, "input": "first", "request_id": "req-wait-true-cancel" }),
        |_| json!(null),
    );
    let turn_id = started["result"]["turn_id"].as_str().unwrap().to_string();
    let req_w = rpc.request("agent.wait", json!({ "session_id": sid, "turn_id": turn_id }));
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    // Cancel agent.wait while the turn is paused in the first agent/start listener (before the others run).
    rpc.notify("$/cancelRequest", json!({ "id": req_w }));
    // The cancel is handled while the turn is still parked: wait's reply arrives before the release.
    let resp_w = rpc.wait(req_w, |_| json!(null));
    assert_eq!(resp_w["error"]["message"], "service call was cancelled", "{resp_w}");
    assert_eq!(
        (resp_w["error"]["code"].as_i64(), resp_w["error"]["data"]["code"].as_str()),
        (Some(-32800), Some("cancelled")),
        "{resp_w}"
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

    let next = rpc.call("agent.prompt", json!({ "session_id": sid, "input": "second" }), |_| json!(null));
    assert_eq!(next["result"]["status"], "started", "subsequent prompt must start cleanly: {next}");

    rpc.call("agent.cancel", json!({ "session_id": sid }), |_| json!(null));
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
    let s = rpc.call("session.create", json!({}), |_| json!(null));
    let sid = s["result"]["session_id"].as_str().unwrap().to_string();

    let active = rpc.call("agent.prompt", json!({ "session_id": sid, "input": "active" }), |_| json!(null));
    assert_eq!(active["result"]["status"], "started", "{active}");
    loop {
        let ev = rpc.read();
        if ev.get("method").and_then(|m| m.as_str()) == Some("event")
            && ev["params"]["type"].as_str() == Some("agent/stream")
        {
            break;
        }
    }

    // Request A commits to the inbox and pauses in the first agent/queue listener.
    let req_a = rpc.request(
        "agent.prompt",
        json!({ "session_id": sid, "input": "follow once", "request_id": "req-hook-start-cancel" }),
    );
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    // Cancel A while it is paused there (after inbox commit, before the other agent/queue listeners), then release the barrier.
    rpc.notify("$/cancelRequest", json!({ "id": req_a }));
    let barrier = rpc.call("peer.info", json!({}), |_| json!(null));
    assert!(barrier.get("error").is_none(), "{barrier}");
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    let _ = stream.flush();
    drop(stream);
    let resp_a = rpc.wait(req_a, |_| json!(null));
    assert_eq!(resp_a["result"]["status"], "queued", "{resp_a}");
    assert!(resp_a["result"]["input_id"].is_string(), "{resp_a}");

    // Retrying with the same request_id must return status="queued", duplicate=true (and not enqueue again).
    let retry = rpc.call(
        "agent.prompt",
        json!({ "session_id": sid, "input": "follow once", "request_id": "req-hook-start-cancel" }),
        |_| json!(null),
    );
    assert_eq!(retry["result"]["status"], "queued", "retry must return status=queued: {retry}");
    assert_eq!(retry["result"]["duplicate"], true, "retry must be marked duplicate=true: {retry}");

    rpc.call("agent.cancel", json!({ "session_id": sid }), |_| json!(null));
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
                    ctx.policy:voter("session/commit-ready", function(ev)
                        if ev and ev.inbox and ev.inbox.follow then
                            for _, item in ipairs(ev.inbox.follow) do
                                if item.text == "req-A" then
                                    if not blocked then
                                        blocked = true
                                        mare.http.request({{ url = "{url}", timeout_ms = 10000 }})
                                    end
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
    let s = rpc.call("session.create", json!({}), |_| json!(null));
    let sid = s["result"]["session_id"].as_str().unwrap().to_string();

    // Start req-B so the agent is busy and req-A goes through queue/commit-ready.
    let resp_b =
        rpc.call("agent.prompt", json!({ "session_id": sid, "input": "req-B", "request_id": "req-B-cross" }), |_| {
            json!(null)
        });
    assert_eq!(resp_b["result"]["status"], "started", "req-B must succeed: {resp_b}");

    // Request A pauses in session/commit-ready on the HTTP barrier.
    let req_a =
        rpc.request("agent.prompt", json!({ "session_id": sid, "input": "req-A", "request_id": "req-A-cross" }));
    let (accept_tx, accept_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = accept_tx.send(listener.accept());
    });
    let (mut stream, _) = accept_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap();

    loop {
        let ev = rpc.read();
        if ev.get("method").and_then(|m| m.as_str()) == Some("event")
            && ev["params"]["type"].as_str() == Some("agent/stream")
        {
            break;
        }
    }

    // Release A's barrier -> A is denied.
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
    let _ = stream.flush();
    drop(stream);

    let resp_a = rpc.wait(req_a, |_| json!(null));
    assert!(resp_a.get("error").is_some(), "req-A must be rejected: {resp_a}");

    // Retrying A with the same request_id must NOT return a forged receipt.
    let retry_a =
        rpc.call("agent.prompt", json!({ "session_id": sid, "input": "req-A", "request_id": "req-A-cross" }), |_| {
            json!(null)
        });
    assert!(retry_a.get("error").is_some(), "retry of denied req-A must fail, not return forged receipt: {retry_a}");

    rpc.call("agent.cancel", json!({ "session_id": sid }), |_| json!(null));
    drop(rpc);
    let _ = child.wait();
}
