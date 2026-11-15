//! M8-F & M8-G behavioral tests ("取消与队列" / shutdown grace & reliable `__close`).

use crate::common::*;
use serde_json::json;

#[tokio::test]
async fn shutdown_grace_ms_does_not_truncate_process_tree_termination() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().config(json!({ "shutdown_grace_ms": 50 })).build().await;
        expose(&h);
        global(&h, "FAKE", fake_mcp_bin());
        global(&h, "DIR", env.home.path().to_string_lossy().to_string());

        exec(
            &h,
            r#"
            C:on("app/shutdown", function()
                mare.task.sleep(500)
            end)
            P = mare.proc.spawn({ cmd = FAKE, args = { "tree", DIR .. "/tree.pid" } })
            "#,
        )
        .await;

        let root_pid: u32 = eval(&h, "return P:pid()").await;
        let pid_file = env.home.path().join("tree.pid");
        let mut grandchild_pid = 0;
        wait_until(WAIT_SECS, "grandchild pid written", || {
            let text = std::fs::read_to_string(&pid_file).unwrap_or_default();
            grandchild_pid = if text.ends_with('\n') { text.trim().parse().unwrap_or(0) } else { 0 };
            async move { grandchild_pid != 0 }
        })
        .await;
        assert!(pid_alive(root_pid) && pid_alive(grandchild_pid));

        let report = h.shutdown_report().await;
        assert!(report.stop_unconfirmed(), "cooperative timeout must be reported as stop_unconfirmed: {report:?}");
        assert!(
            report.unconfirmed_tasks.contains(&"cooperative_shutdown"),
            "expected cooperative_shutdown in unconfirmed_tasks: {report:?}"
        );
        assert!(
            report.unconfirmed_trees.is_empty(),
            "process tree termination must complete even after shutdown_grace_ms expires: {report:?}"
        );
        wait_until(5, "process tree ended after untruncated shutdown", || async move {
            !pid_alive(root_pid) && !pid_alive(grandchild_pid)
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn close_unlock_and_cleanup_deliver_when_cancelled() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);

        let ok: bool = eval(
            &h,
            r#"
            local lock_tx, lock_rx = mare.task.channel()
            local cleanup_tx, cleanup_rx = mare.task.channel()
            -- Pre-fill cleanup queue so delivery must not depend on an empty queue or yielding.
            for i = 1, 8 do
                cleanup_tx:send("pre-" .. i)
            end
            lock_tx:send(true)

            local timed_out = not mare.task.timeout(10, function()
                lock_rx:recv()
                local _guard <close> = setmetatable({}, {
                    __close = function()
                        assert(cleanup_tx:send("cleanup-from-close"))
                        assert(lock_tx:send(true))
                    end,
                })
                mare.task.sleep(5000)
            end)
            assert(timed_out, "expected inner task to be cancelled by timeout")

            -- Lock must be immediately acquirable after cancellation.
            local got_lock = lock_rx:try_recv()
            assert(got_lock == true, "lock was not released by __close")

            local saw_cleanup = false
            while true do
                local v = cleanup_rx:try_recv()
                if v == nil then break end
                if v == "cleanup-from-close" then
                    saw_cleanup = true
                end
            end
            return saw_cleanup
            "#,
        )
        .await;
        assert!(ok, "__close must reliably deliver unlock and cleanup signals");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn bounded_task_channel_enforces_capacity_and_rejects_invalid() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        expose(&h);

        let ok: bool = eval(
            &h,
            r#"
            local ok0 = pcall(mare.task.channel, 0)
            local ok_neg = pcall(mare.task.channel, -1)
            assert(not ok0 and not ok_neg, "non-positive capacity must fail")

            local tx, rx = mare.task.channel(1)
            assert(tx:try_send("first") == true)
            assert(tx:try_send("second") == false, "bounded channel must reject try_send when full")

            local sent_after_drain = false
            local waiter = C:spawn(function()
                assert(tx:send("third") == true)
                sent_after_drain = true
            end)
            mare.task.sleep(20)
            assert(not sent_after_drain, "bounded send must wait while full")
            assert(rx:recv() == "first")
            assert(rx:recv() == "third")
            waiter:wait()
            return sent_after_drain
            "#,
        )
        .await;
        assert!(ok);
        h.shutdown().await;
    })
    .await;
}
