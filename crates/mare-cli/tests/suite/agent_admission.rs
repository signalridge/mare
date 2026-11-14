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
            STARTS = {}; C:on("agent/start", function(e) STARTS[#STARTS+1] = e end)
            ENDS = {}; C:on("agent/end", function(e) ENDS[#ENDS+1] = e end)
            FIRST = A:try_prompt(nil, "automatic", OWNER, {source="test"})
            SECOND = A:try_prompt(nil, "must never queue", OWNER)
            return mare.json.encode({ first=FIRST, second=SECOND, busy=A:busy(nil) })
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
            eval(&h, "return STARTS[1].turn_id, ENDS[1].turn_id, ENDS[1].text, #A:messages(nil)").await;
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
            local a = A:try_prompt(nil,"old",{session_id=info.id,generation="old"})
            local b = A:try_prompt(nil," ",owner)
            local c = A:try_prompt(nil,"x",owner,{turn_id="forged"})
            local d = A:try_prompt(nil,"x",owner,"bad")
            local e = A:try_prompt(nil,"x",owner,{tools={42}})
            local f = A:try_prompt(nil,"x",{session_id="wrong",generation=info.generation})
            return {a.status,b.status,c.status,d.status,e.status,f.status}
        "#,
        )
        .await;
        assert_eq!(statuses, ["stale", "rejected", "rejected", "rejected", "rejected", "stale"]);
        assert!(!eval::<bool>(&h, "return A:busy(nil)").await);
        assert_eq!(eval::<usize>(&h, "return #A:messages(nil)").await, 0);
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
            C:on("agent/stream", function() STREAM = true end)
            C:on("agent/end", function(e)
                ENDS[#ENDS + 1] = e
                if #ENDS == 1 then
                    local i = S:info()
                    CANCELLED_ADMISSION = A:try_prompt(nil, 'cancelled successor', {session_id=i.id, generation=i.generation}).status
                end
            end)
            local info = S:info()
            START = A:try_prompt(nil, "run", {session_id=info.id, generation=info.generation})
        "#,
        )
        .await;
        wait_until(10, "stream", || {
            let h = h.clone();
            async move { eval::<bool>(&h, "return STREAM").await }
        })
        .await;
        exec(&h, r#"C:emit("frontend/abort-turn", {turn_id="wrong"})"#).await;
        assert!(eval::<bool>(&h, "return A:busy(nil)").await);
        exec(&h, r#"C:emit("frontend/abort-turn", {turn_id=START.turn_id})"#).await;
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
            NEXT = A:try_prompt(nil, "after cancel", {session_id=i.id, generation=i.generation})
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
        exec(&h, "local i=S:info(); OLD={session_id=i.id,generation=i.generation}; S:new(nil)").await;
        let status: String = eval(&h, "return A:try_prompt(nil,'old work',OLD).status").await;
        assert_eq!(status, "stale");
        assert!(!eval::<bool>(&h, "return A:busy(nil)").await);
        h.shutdown().await;
    })
    .await
}

#[test]
fn rpc_idle_admission_has_matching_identity_and_busy_results() {
    use std::io::BufReader;
    use std::process::{Command, Stdio};
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("script.json");
    std::fs::write(&script, json!([{ "text": "slow ".repeat(1000), "delay_ms": 10 }]).to_string()).unwrap();
    let mut child = Command::new(mare_bin())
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
    let info = rpc.call("session.new", json!({}), |_| json!(null));
    let owner = &info["result"];
    assert!(owner["generation"].is_string(), "{info}");
    let stale =
        rpc.call("prompt.try", json!({"text":"old","sessionId":owner["id"],"generation":"old"}), |_| json!(null));
    assert_eq!(stale["result"]["status"], "stale");
    let invalid_opt = rpc.call(
        "prompt.try",
        json!({
            "text": "bad opt",
            "sessionId": owner["id"],
            "generation": owner["generation"],
            "options": { "turnId": "forged" }
        }),
        |_| json!(null),
    );
    assert_eq!(invalid_opt["error"]["code"], -32602, "{invalid_opt}");
    let params = json!({
        "text": "start",
        "sessionId": owner["id"],
        "generation": owner["generation"],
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
            IMAGE_END=nil; C:on("agent/end",function(e) IMAGE_END=e end)
            local i=S:info()
            local images={{type="image",data="original",mime="image/png"}}
            local result=A:try_prompt(nil,"image input",{session_id=i.id,generation=i.generation},{images=images})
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
            S:load(nil,LOCKED_PATH)
            local i=S:info(); assert(i.readonly)
            return A:try_prompt(nil,"should reject",{session_id=i.id,generation=i.generation}).status
        "#,
        )
        .await;
        assert_eq!(status, "rejected");
        assert!(!eval::<bool>(&h, "return A:busy(nil)").await);
        drop(lock);

        let poisoned_json: String = eval(
            &h,
            r#"
            S:new(nil)
            local i = S:info()
            mare.task.fail_session("disk full")
            return mare.json.encode(A:try_prompt(nil, "after poison", {session_id=i.id, generation=i.generation}))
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
            local vid_img = A:try_prompt(nil, "watch", owner, {
                images = { { type = "video", mime = "video/mp4", data = "AAAA" } },
            })
            local vid_content = A:try_prompt(nil, "watch", owner, {
                content = { { type = "video", mime = "video/mp4", data = "AAAA" } },
            })
            local aud_img = A:try_prompt(nil, "listen", owner, {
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
