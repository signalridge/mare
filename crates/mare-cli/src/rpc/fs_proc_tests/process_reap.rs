use super::*;

#[tokio::test]
async fn proc_service_spawn_non_pty_exits_and_frees_slot_when_descendant_inherits_pipes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            let marker = ws.path().join("child.pid");
            let host = test_host(ws.path()).await;

            let cmd = format!("sleep 30 & echo $! > '{}'; echo complete", marker.display());
            host.lua().globals().set("REAP_CMD", cmd).unwrap();
            let (out, exit_code, drain_timed_out): (String, Option<i32>, Option<bool>) = proc_eval(
                &host,
                r#"
                RPC:connect("conn-bg")
                local P = assert(RPC:context("conn-bg"):get("proc"))
                local chunks, exited = {}, nil
                P:spawn({
                    process_id = "p-bg",
                    command = { "sh", "-c", REAP_CMD },
                    tty = false,
                    on_output = function(ev) chunks[#chunks + 1] = mare.crypto.base64_decode(ev.data_base64) end,
                    on_exit = function(ev) exited = ev end,
                })
                local deadline = mare.task.now() + 30000
                while exited == nil and mare.task.now() < deadline do
                    mare.task.sleep(20)
                end
                assert(exited ~= nil, "on_exit must arrive promptly even when a descendant keeps pipes open")
                return table.concat(chunks), exited.exit_code, exited.output_drain_timed_out
                "#,
            )
            .await;

            assert_eq!(exit_code, Some(0));
            assert_eq!(drain_timed_out, Some(true));
            assert!(out.contains("complete"), "stdout: {out:?}");
            assert_eq!(mare_binding::proc::active_proc_count(), 0);

            let reused_code: Option<i32> = proc_eval(
                &host,
                r#"
                local P = assert(RPC:context("conn-bg"):get("proc"))
                local exited = nil
                P:spawn({
                    process_id = "p-bg",
                    command = { "sh", "-c", "echo reused" },
                    tty = false,
                    on_exit = function(ev) exited = ev end,
                })
                local deadline = mare.task.now() + 30000
                while exited == nil and mare.task.now() < deadline do
                    mare.task.sleep(15)
                end
                assert(exited ~= nil, "expected p-bg reuse exit")
                return exited.exit_code
                "#,
            )
            .await;
            assert_eq!(reused_code, Some(0));
            assert_eq!(mare_binding::proc::active_proc_count(), 0);

            let _child_pid: u32 = std::fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
            rpc_disconnect(&host, "conn-bg").await;

            #[cfg(unix)]
            assert_pid_terminated(_child_pid, "lingering child must be terminated on disconnect").await;

            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn proc_service_spawn_non_pty_single_open_pipe_times_out_within_single_deadline() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            let marker = ws.path().join("single_pipe.pid");
            let host = test_host(ws.path()).await;

            let cmd = format!("sleep 0.16 & sleep 30 >/dev/null & echo $! > '{}'; echo complete", marker.display());
            host.lua().globals().set("PIPE_CMD", cmd).unwrap();
            let (out, exit_code, drain_timed_out, complete_ms, exited_ms): (
                String,
                Option<i32>,
                Option<bool>,
                Option<i64>,
                i64,
            ) = proc_eval(
                &host,
                r#"
                RPC:connect("conn-pipe")
                local P = assert(RPC:context("conn-pipe"):get("proc"))
                local chunks, exited, complete_ms, exited_ms = {}, nil, nil, nil
                P:spawn({
                    process_id = "p-single-pipe",
                    command = { "sh", "-c", PIPE_CMD },
                    tty = false,
                    on_output = function(ev)
                        local s = mare.crypto.base64_decode(ev.data_base64)
                        chunks[#chunks + 1] = s
                        if not complete_ms and table.concat(chunks):find("complete", 1, true) then
                            complete_ms = mare.task.now()
                        end
                    end,
                    on_exit = function(ev)
                        exited = ev
                        exited_ms = mare.task.now()
                    end,
                })
                local deadline = mare.task.now() + 30000
                while exited == nil and mare.task.now() < deadline do
                    mare.task.sleep(10)
                end
                assert(exited ~= nil, "on_exit must arrive promptly")
                return table.concat(chunks), exited.exit_code, exited.output_drain_timed_out, complete_ms, exited_ms
                "#,
            )
            .await;

            assert_eq!(exit_code, Some(0));
            assert_eq!(drain_timed_out, Some(true));
            assert!(out.contains("complete"), "stdout: {out:?}");
            let complete_ms = complete_ms.expect("complete output timestamp must be recorded before exit");
            let drained = std::time::Duration::from_millis(exited_ms.saturating_sub(complete_ms) as u64);
            // The exact shared 250ms deadline contract is checked in-memory by
            // `mare_binding::proc::core::tests::drain_pipe_tasks_shares_single_deadline_when_one_pipe_closes_early`;
            // here we only bound against waiting for the 30s lingering stderr holder under CI load.
            let max_drain = crate::testkit::scaled_test_timeout(std::time::Duration::from_millis(1500));
            assert!(
                drained < max_drain,
                "on_exit must time out promptly instead of waiting for the 30s stderr holder (took {drained:?}, limit {max_drain:?})"
            );

            let _child_pid: u32 = std::fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
            rpc_disconnect(&host, "conn-pipe").await;
            assert_eq!(mare_binding::proc::active_proc_count(), 0);

            #[cfg(unix)]
            assert_pid_terminated(_child_pid, "lingering child must be terminated on disconnect").await;

            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn proc_service_disconnect_during_pipe_drain_terminates_lingering_descendant() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            let marker = ws.path().join("in_flight_drain.pid");
            let host = test_host(ws.path()).await;

            let cmd = format!("sleep 30 & echo $! > '{}'; echo complete", marker.display());
            host.lua().globals().set("DRAIN_CMD", cmd).unwrap();
            let _: () = proc_eval(
                &host,
                r#"
                RPC:connect("conn-drain-dc")
                local P = assert(RPC:context("conn-drain-dc"):get("proc"))
                local seen = ""
                P:spawn({
                    process_id = "p-drain-dc",
                    command = { "sh", "-c", DRAIN_CMD },
                    tty = false,
                    on_output = function(ev) seen = seen .. mare.crypto.base64_decode(ev.data_base64) end,
                })
                for _ = 1, 2000 do
                    if seen:find("complete", 1, true) then break end
                    mare.task.sleep(5)
                end
                assert(seen:find("complete", 1, true), "expected stdout delta from spawned process")
                "#,
            )
            .await;

            let _child_pid: u32 = std::fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
            rpc_disconnect(&host, "conn-drain-dc").await;
            assert_eq!(mare_binding::proc::active_proc_count(), 0);

            #[cfg(unix)]
            assert_pid_terminated(
                _child_pid,
                "lingering child must be terminated when owner disconnects during pipe drain",
            )
            .await;

            host.shutdown().await;
        })
        .await;
}

#[tokio::test]
async fn proc_service_lingering_tree_reaped_naturally_without_further_calls() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let ws = tempfile::tempdir().unwrap();
            let marker = ws.path().join("natural_exit.pid");
            let host = test_host(ws.path()).await;

            let cmd = format!("sleep 0.8 >/dev/null 2>&1 & echo $! > '{}'; echo complete", marker.display());
            host.lua().globals().set("NAT_CMD", cmd).unwrap();
            let exit_code: Option<i32> = proc_eval(
                &host,
                r#"
                RPC:connect("conn-natural")
                local P = assert(RPC:context("conn-natural"):get("proc"))
                local exited = nil
                P:spawn({
                    process_id = "p-natural-reap",
                    command = { "sh", "-c", NAT_CMD },
                    tty = false,
                    on_exit = function(ev) exited = ev end,
                })
                for _ = 1, 200 do
                    if exited ~= nil then break end
                    mare.task.sleep(15)
                end
                assert(exited ~= nil, "on_exit must arrive promptly")
                return exited.exit_code
                "#,
            )
            .await;
            assert_eq!(exit_code, Some(0));
            assert_eq!(mare_binding::proc::active_proc_count(), 0);
            assert!(
                mare_binding::proc::active_lingering_tree_count() >= 1,
                "lingering tree + sandbox guard must be tracked while descendant is alive"
            );

            let reaped = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while mare_binding::proc::active_lingering_tree_count() > 0 {
                    // sleep-ok: poll until background lingering reaper drops exited tree
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            })
            .await;
            assert!(reaped.is_ok(), "background reaper must drop lingering tree without further proc calls");

            let _child_pid: u32 = std::fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
            #[cfg(unix)]
            assert_pid_terminated(_child_pid, "natural-exit lingering child must be terminated").await;

            rpc_disconnect(&host, "conn-natural").await;
            host.shutdown().await;
        })
        .await;
}
