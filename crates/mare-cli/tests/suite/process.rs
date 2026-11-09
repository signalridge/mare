//! Processes and background jobs (SPEC §5.7, §8 #5): bounded waits, complete spill files, whole
//! process trees cleaned up, the job ring buffer, background notifications and the
//! foreground-timeout → background hand-off (dsh jobs, pi bash-executor tests).
#![cfg(unix)]

use crate::common::*;
use serde_json::json;

#[tokio::test]
async fn wait_honours_the_deadline_after_streams_close() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let (timed_out, ms): (bool, f64) = eval(
            &h,
            r#"local t0 = mare.task.clock()
               local r = mare.proc.run({ cmd = "sh", args = { "-c", "exec >&- 2>&-; sleep 30" }, timeout_ms = 300 })
               return r.timed_out, mare.task.clock() - t0"#,
        )
        .await;
        assert!(timed_out && ms < 5000.0, "{ms}ms");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn spill_file_holds_the_complete_output() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let spill = env.cwd.join("spill.log");
        global(&h, "SPILL", spill.to_string_lossy().to_string());
        let (dropped, in_mem): (i64, usize) = eval(
            &h,
            r#"local r = mare.proc.run({ cmd = "sh", args = { "-c", "seq 1 50000" }, max_output = 1000, spill = SPILL })
               return r.dropped, #r.stdout"#,
        )
        .await;
        assert!(dropped > 0 && in_mem <= 1000);
        assert_eq!(std::fs::read_to_string(&spill).unwrap().lines().count(), 50000);
        h.shutdown().await;
    })
    .await
}

fn alive(pid: &str) -> bool {
    std::process::Command::new("kill").args(["-0", pid]).status().is_ok_and(|s| s.success())
}

/// Start `snippet` (Lua) where `TREE(name)` is a shell command that leaves a grandchild running and
/// records its pid; assert every named grandchild dies.
async fn assert_trees_die(snippet: &str, names: &[&str]) {
    let env = TestEnv::new().await;
    let h = env.host().no_session().build().await;
    let dir = env.cwd.to_string_lossy().to_string();
    global(&h, "DIR", dir);
    exec(&h, r#"function TREE(name) return "sleep 120 & echo $! > " .. DIR .. "/" .. name .. ".pid; wait" end"#).await;
    exec(&h, snippet).await;
    for name in names {
        let pidfile = env.cwd.join(format!("{name}.pid"));
        wait_until(3, &format!("{name}: grandchild pid"), || {
            let p = pidfile.clone();
            async move { std::fs::read_to_string(&p).is_ok_and(|s| !s.trim().is_empty()) }
        })
        .await;
        let pid = std::fs::read_to_string(&pidfile).unwrap().trim().to_string();
        wait_until(3, &format!("{name}: grandchild {pid} to exit"), || {
            let pid = pid.clone();
            async move { !alive(&pid) }
        })
        .await;
    }
    h.shutdown().await;
}

#[tokio::test]
async fn timeout_and_cancel_end_the_whole_process_tree() {
    local(assert_trees_die(
        r#"local a = mare.proc.run({ cmd = "sh", args = { "-c", TREE("timeout") }, timeout_ms = 300 })
           local tok = mare.task.token()
           mare.task.spawn(function() mare.task.sleep(300); tok:cancel() end)
           local b = mare.proc.run({ cmd = "sh", args = { "-c", TREE("cancel") }, cancel = tok })
           assert(a.timed_out and b.cancelled)"#,
        &["timeout", "cancel"],
    ))
    .await
}

#[tokio::test]
async fn trees_ignoring_sigterm_are_killed_after_the_grace_and_the_stop_is_confirmed() {
    // SPEC §3.6 part five: SIGTERM → grace → SIGKILL the group → bounded reap; confirmed stops
    // report no stop_unconfirmed, and job:stop / proc.run never block past the grace + reap
    local(assert_trees_die(
        r#"local stubborn = function(name) return "trap '' TERM; " .. TREE(name) end
           local t0 = mare.task.clock()
           local r = mare.proc.run({ cmd = "sh", args = { "-c", stubborn("run") }, timeout_ms = 200, kill_grace_ms = 300 })
           assert(r.timed_out and not r.stop_unconfirmed, "run: " .. tostring(r.stop_unconfirmed))
           local j = mare.proc.start({ cmd = "sh", args = { "-c", stubborn("job") } })
           mare.task.sleep(200)
           local s = j:stop({ grace_ms = 300 })
           assert(s.stopped and not s.stop_unconfirmed and j:status().state == "exited", "job stop")
           assert(mare.task.clock() - t0 < 5000, "stops are bounded")"#,
        &["run", "job"],
    ))
    .await
}

#[tokio::test]
async fn job_kill_and_dropped_handle_end_the_whole_process_tree() {
    local(assert_trees_die(
        r#"J = mare.proc.start({ cmd = "sh", args = { "-c", TREE("kill") } })
           local d = mare.proc.start({ cmd = "sh", args = { "-c", TREE("drop") } })
           mare.task.sleep(200)
           J:kill("KILL")
           d = nil
           collectgarbage("collect"); collectgarbage("collect")"#,
        &["kill", "drop"],
    ))
    .await
}

#[tokio::test]
async fn job_ring_buffer_keeps_head_and_tail_and_reports_dropped_bytes() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let (dropped, text, peek, done): (i64, String, String, bool) = eval(
            &h,
            r#"local j = mare.proc.start({ cmd = "sh", args = { "-c", "printf 'FIRST'; seq 1 2000; printf 'LAST'" }, buffer_bytes = 100 })
               local st = j:wait({ timeout_ms = 5000 })
               assert(st.state == "exited" and st.code == 0)
               local r = j:read({ max_bytes = 1000 })
               local p = j:read_at(0, { max_bytes = 5 })
               return r.dropped, r.text, p.text, j:read().done"#,
        )
        .await;
        // head + tail survive (first errors aren't lost), the dropped middle is counted and marked
        assert!(dropped > 0, "dropped={dropped}");
        assert!(text.starts_with("FIRST") && text.ends_with("LAST"), "{text}");
        assert!(text.contains("bytes omitted"), "{text}");
        assert_eq!(peek, "FIRST", "read_at(0) peeks the kept head");
        assert!(done);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn background_job_completion_wakes_the_idle_agent() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": {
                "description": "Print a greeting later", "command": "sleep 0.3; echo hello-from-job",
                "run_in_background": true } }] },
            { "text": "started" },
            { "text": "noted" }
        ]);
        let h = env.host().faux(script).build().await;
        expose(&h);
        let res = h.prompt("go", json!({})).await.unwrap();
        assert!(res.to_string().contains("Started background job bash-"), "{res}");
        wait_until(8, "the completion notification and the wake-up turn", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"local seen = false
                       local m = A:messages(nil)
                       for _, x in ipairs(m) do
                         if x.notification and x.content[1].text:find("hello-from-job", 1, true) then seen = true end
                       end
                       return seen and not A:busy(nil) and m[#m].role == "assistant""#,
                )
                .await
            }
        })
        .await;
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn foreground_timeout_moves_the_command_to_the_background() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": "echo early; sleep 1; echo late", "timeout_ms": 200 } }] },
            { "tool_calls": [{ "name": "job_list", "arguments": {} }] },
            { "text": "listed" }
        ]);
        let h = env.host().faux(script).build().await;
        expose(&h);
        let res = h.prompt("slow", json!({})).await.unwrap();
        assert!(res["error"].is_null(), "{res}");
        let t = tool_results(&h).await;
        assert!(t.contains("[still running after 200ms; moved to background job bash-"), "{t}");
        assert!(t.contains("early"), "output so far is attached: {t}");
        assert!(t.contains("[bash] running"), "job_list shows it: {t}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn finished_jobs_beyond_the_cap_are_pruned_least_recently_used_first() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().config(json!({ "plugins": { "jobs": { "max_jobs": 2 } } })).build().await;
        global(&h, "J", h.service_table("jobs").unwrap());
        global(&h, "C", mare_kernel::root_ctx(&h.kernel).unwrap());
        let (kept, first_gone, recent_kept): (i64, bool, bool) = eval(
            &h,
            r#"local function run(i)
                 local j = assert(J:start(C, { kind = "bash", description = "j" .. i, cmd = "true" }))
                 j.handle:wait({ timeout_ms = 5000 })
                 mare.task.sleep(20) -- let the job's finish bookkeeping run
                 return j
               end
               local a, b = run(1), run(2)
               J:get(C, a.id) -- a used more recently than b
               local c = run(3)
               return #J:list(C), J:get(C, b.id) == nil, J:get(C, a.id) ~= nil"#,
        )
        .await;
        assert_eq!(kept, 2);
        assert!(first_gone && recent_kept, "LRU: the least recently used finished job goes first");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn spawned_commands_lead_their_own_session() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        // setsid (Codex detach_from_tty): the shell is a session leader, so a terminal hangup or
        // signal to mare's group doesn't reach it, and stop_tree's group signals cover its tree
        let out: String = eval(
            &h,
            r#"local r = mare.proc.run({ cmd = "sh", args = { "-c", 'test "$(ps -o pgid= -p $$ | tr -d " ")" = "$$" && echo leader' } })
               return r.stdout"#,
        )
        .await;
        assert_eq!(out.trim(), "leader");
        h.shutdown().await;
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn spawned_commands_get_the_parent_death_signal() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        // PR_SET_PDEATHSIG (Codex process_group.rs): the child gets SIGTERM if mare dies
        let out: String = eval(
            &h,
            r#"local r = mare.proc.run({ cmd = "python3", args = { "-c",
                 "import ctypes;l=ctypes.CDLL(None);v=ctypes.c_int();l.prctl(2,ctypes.byref(v));print(v.value)" } })
               return r.stdout"#,
        )
        .await;
        assert_eq!(out.trim(), "15", "SIGTERM");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn command_output_is_decoded_not_mangled() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        // non-UTF-8 output is decoded (Codex guess: Windows-1252 smart quotes, not Cyrillic),
        // UTF-8 stays whole (pi-rust output_decode)
        let out: String = eval(
            &h,
            r#"local r = mare.proc.run({ cmd = "sh", args = { "-c", "printf '\\223test\\224\\n'; printf '\\344\\270\\255\\346\\226\\207\\n'" } })
               return r.stdout"#,
        )
        .await;
        assert_eq!(out, "\u{201c}test\u{201d}\n中文\n");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn a_shell_that_exits_with_background_children_returns_promptly() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        // the background sleep keeps the pipes open; run returns once the shell exits (pi bash.ts)
        let (out, bg, ms): (String, bool, f64) = eval(
            &h,
            r#"local t0 = mare.task.clock()
               local r = mare.proc.run({ cmd = "sh", args = { "-c", "sleep 30 & echo hi" } })
               return r.stdout, r.background_left == true, mare.task.clock() - t0"#,
        )
        .await;
        assert_eq!(out.trim(), "hi");
        assert!(bg && ms < 5000.0, "background_left={bg} after {ms}ms");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn an_interrupt_is_sigint_before_the_hard_stop() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        // the command's INT handler runs (Codex: interrupt first, then terminate the group)
        let out: String = eval(
            &h,
            r#"local tok = mare.task.token()
               mare.task.spawn(function() mare.task.sleep(300); tok:cancel() end)
               local r = mare.proc.run({ cmd = "sh", args = { "-c", "trap 'echo got-int; exit 0' INT; sleep 30 & wait" }, cancel = tok })
               return r.stdout"#,
        )
        .await;
        assert!(out.contains("got-int"), "{out}");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn stopping_a_pty_sends_the_interrupt_character_first() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        // a program that handles Ctrl+C itself gets to: \x03 arrives before any signal
        let out: String = eval(
            &h,
            r#"local p = mare.pty.spawn({ cmd = "sh", args = { "-c", "trap 'echo got-ctrl-c; exit 0' INT; while :; do sleep 0.1; done" } })
               mare.task.sleep(300)
               p:stop({ grace_ms = 2000 })
               local seen = ""
               while true do
                   local chunk = p:read()
                   if not chunk then break end
                   seen = seen .. chunk
               end
               return seen"#,
        )
        .await;
        assert!(out.contains("got-ctrl-c"), "{out:?}");
        h.shutdown().await;
    })
    .await
}

/// writing to a terminal whose program isn't reading must not stall the (single-threaded)
/// runtime: input goes through a writer thread (Codex utils/pty), timers keep running
#[cfg(unix)]
#[tokio::test]
async fn pty_write_does_not_block_the_runtime() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let ms: f64 = eval(
            &h,
            r#"local p = mare.pty.spawn({ cmd = "sh", args = { "-c", "stty raw -echo; sleep 2" } })
               mare.task.sleep(300)
               local t0 = mare.task.clock()
               p:write(string.rep("x", 4 * 1024 * 1024))
               local ms = mare.task.clock() - t0
               p:kill()
               return ms"#,
        )
        .await;
        assert!(ms < 1000.0, "write blocked for {ms}ms");
        h.shutdown().await;
    })
    .await
}

/// a job whose leader exited but left a background child in its group: the group stays
/// registered, so mare still ends it on exit (pi bash.ts keeps the detached group)
#[cfg(unix)]
#[tokio::test]
async fn an_exited_jobs_leftover_children_end_with_mare() {
    let env = TestEnv::new().await;
    let pidfile = env.home.path().join("orphan.pid");
    let script = env.home.path().join("faux.json");
    let cmd = format!("sleep 61 > /dev/null 2>&1 & echo $! > {}", pidfile.display());
    std::fs::write(
        &script,
        json!([{ "tool_calls": [{ "name": "bash", "arguments": { "command": cmd, "run_in_background": true } }] }, { "text": "done" }]).to_string(),
    )
    .unwrap();
    let st = std::process::Command::new(mare_bin())
        .args(["--yolo", "--model", "faux/echo", "-p", "go"])
        .env("MARE_HOME", env.home.path())
        .env("MARE_FAUX_SCRIPT", &script)
        .current_dir(&env.cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(st.success());
    let pid: i32 = std::fs::read_to_string(&pidfile).expect("the command ran").trim().parse().unwrap();
    let t0 = std::time::Instant::now();
    while unsafe { libc::kill(pid, 0) } == 0 {
        if t0.elapsed() > std::time::Duration::from_secs(5) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
            panic!("the leftover child {pid} outlived mare");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// macOS has no parent-death signal: a running background group is also recorded on disk
/// (`<state>/pgroups/<mare pid>`) so the next mare can end it if this one is killed; the record
/// goes when the group does (SPEC §8.1). The sweep itself: mare-binding `pgroups` tests.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn background_groups_are_registered_on_disk_until_they_end() {
    local(async {
        let env = TestEnv::new().await;
        let h = env.host().no_session().build().await;
        let reg = env.home.path().join("state/pgroups").join(std::process::id().to_string());
        let pid: i64 = eval(&h, r#"J = mare.proc.start({ cmd = "sleep", args = { "30" } }); return J:pid()"#).await;
        let text = std::fs::read_to_string(&reg).unwrap_or_default();
        assert!(text.starts_with(&format!("owner {} ", std::process::id())), "{text:?}");
        assert!(text.lines().any(|l| l.starts_with(&format!("{pid} "))), "{text:?}");
        exec(&h, r#"J:stop({ grace_ms = 200 })"#).await;
        let r = reg.clone();
        wait_until(10, "the registry to drop the ended group", move || {
            let r = r.clone();
            async move { !r.exists() }
        })
        .await;
        h.shutdown().await;
    })
    .await
}

/// Resuming a session whose background jobs were still running when mare exited: they are
/// marked interrupted and the model is told, once, with its next request (SPEC §8.1).
#[tokio::test]
async fn a_resume_tells_the_model_which_background_jobs_were_lost() {
    local(async {
        let env = TestEnv::new().await;
        let job = |event: &str, id: &str| {
            json!({ "type": "custom", "kind": "job", "data": { "event": event, "id": id, "kind": "bash", "description": format!("cmd {id}") } })
        };
        env.write_session(
            "2026-01-01T00-00-00_test.jsonl",
            &[
                msg("u1", None, "user", "start the servers"),
                msg("a1", Some("u1"), "assistant", "started"),
                job("start", "bash-lost1"),
                job("start", "bash-done1"),
                job("end", "bash-done1"),
            ],
        );
        let h = env.host().faux(json!([{ "text": "ok" }, { "text": "ok" }])).resume().build().await;
        expose(&h);
        h.prompt("are they up?", json!({})).await.unwrap();
        let ctx_text: String = eval(&h, "return mare.json.encode(A:messages(nil))").await;
        assert!(ctx_text.contains("were stopped when mare exited"), "{ctx_text}");
        assert!(ctx_text.contains("bash-lost1: cmd bash-lost1"), "{ctx_text}");
        assert!(!ctx_text.contains("bash-done1:"), "a finished job is not reported: {ctx_text}");
        h.prompt("and now?", json!({})).await.unwrap();
        let again: String = eval(&h, "return mare.json.encode(A:messages(nil))").await;
        assert_eq!(again.matches("were stopped when mare exited").count(), 1, "told once");
        h.shutdown().await;
    })
    .await
}
