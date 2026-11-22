use super::*;

/// The writer is swapped to the kernel's /dev/full only in an isolated test process. The child
/// is held at a real approval while its transcript fd is changed, so its next message hits ENOSPC.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn child_transcript_disk_failure_after_tool_start_is_reported_without_claiming_an_ack() {
    const CHILD: &str = "MARE_TEST_CHILD_TRANSCRIPT_DISK_FAILURE";
    if std::env::var_os(CHILD).is_none() {
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "suite::subagents::lifecycle::child_transcript_disk_failure_after_tool_start_is_reported_without_claiming_an_ack",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .kill_on_drop(true);
        let output = tokio::time::timeout(std::time::Duration::from_secs(40), command.output())
            .await
            .expect("isolated disk-failure test timed out")
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    local(async {
        use std::os::fd::AsRawFd;
        let env = TestEnv::new().await;
        let mut b = env
            .host()
            .builtins(&["subagent", "agents"])
            .faux(write_script("fault-side-effect.txt"))
            .config(json!({ "plugins": { "permissions": { "enabled": true } } }))
            .args(json!({ "permission": "auto" }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "CWD", env.cwd.to_string_lossy().to_string());
        exec(
            &h,
            r#"
            ASKED, RELEASE, DONE, DONE_OK, DONE_ERROR = false, false, false, nil, nil
            C.cordis:get("policy"):voter("tool/approval", function()
              ASKED = true
              while not RELEASE do mare.task.sleep(10) end
              return {decision="allow", grant="allow"}
            end)
            local a = mare.subagent.spawn({prompt="write", label="writer", cwd=CWD,
              no_session=true, permission="read-only"})
            mare.task.spawn(function()
              DONE_OK, DONE_ERROR = pcall(a.wait, a)
              DONE = true
            end)
        "#,
        )
        .await;
        wait_until(20, "child approval", || async { eval::<bool>(&h, "return ASKED").await }).await;
        let path: String = eval(&h, "return S:children()[1].path").await;
        let path = std::path::PathBuf::from(path);
        let transcript_fd = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .find_map(|entry| {
                let fd: i32 = entry.file_name().to_string_lossy().parse().ok()?;
                let target = std::fs::read_link(entry.path()).ok()?;
                if target != path {
                    return None;
                }
                let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
                (flags >= 0 && flags & libc::O_ACCMODE == libc::O_RDWR).then_some(fd)
            })
            .expect("open child transcript fd");
        let full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
        // SAFETY: this is a dedicated subprocess, the child is paused before its next write,
        // and transcript_fd is the open descriptor owned by that child's SessionFile.
        assert_eq!(unsafe { libc::dup2(full.as_raw_fd(), transcript_fd) }, transcript_fd);
        exec(&h, "RELEASE = true").await;
        wait_until(20, "child to report transcript failure", || async { eval::<bool>(&h, "return DONE").await }).await;
        let (ok, error): (bool, String) = eval(&h, "return DONE_OK, tostring(DONE_ERROR)").await;
        assert!(!ok && error.contains("child transcript persistence failed"), "{error}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("fault-side-effect.txt")).unwrap(), "hi");
        let entries = mare_store::read_entries(&path).unwrap();
        assert!(entries.iter().any(|e| e["type"] == "message" && e["message"]["role"] == "assistant"));
        assert!(!entries.iter().any(|e| e["type"] == "tool_state"));
        assert!(!entries.iter().any(|e| e["type"] == "state" && e["state"] == "closed"));
        h.shutdown().await;
    })
    .await
}

/// Kill a real host while a child tool has performed a side effect but not returned. The
/// transcript is intentionally only a conversation record: no started/ack or recovery claim.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn killed_child_host_leaves_no_false_tool_recovery_evidence() {
    const CONTROL: &str = "MARE_TEST_CHILD_CRASH_CONTROL";
    if let Some(control) = std::env::var_os(CONTROL) {
        local(async {
            let control = std::path::PathBuf::from(control);
            let home = control.join("home");
            let cwd = control.join("work");
            std::fs::create_dir_all(home.join("config/plugins")).unwrap();
            std::fs::create_dir_all(&cwd).unwrap();
            std::fs::write(
                home.join("config/plugins/crash-probe.lua"),
                r#"
              return {name="crash-probe", inject={"tools"}, apply=function(ctx)
                if mare.mode == "child" then
                  ctx.tools:register("crash_probe", {description="crash probe", side_effect="write",
                    idempotent=false, parameters={type="object", properties={}}, execute=function()
                      assert(mare.fs.write(mare.cwd .. "/side-effect", "written"))
                      while true do mare.task.sleep(1000) end
                    end})
                end
              end}
            "#,
            )
            .unwrap();
            // This process is exclusively the crash fixture.
            unsafe { std::env::set_var("MARE_HOME", &home) };
            mare_shared::ui::install_hooks(mare_tui::hooks());
            let h = mare_host::Host::new(mare_host::HostOptions {
                cwd: cwd.clone(),
                mode: mare_shared::ui::Mode::Print,
                config: json!({"model":"faux/echo", "plugins": {
                    "permissions":{"enabled":false},
                    "provider-faux":{"script_json":json!([{"tool_calls":[{"name":"crash_probe", "arguments":{}}]}]).to_string()}
                }}),
                load_init: false,
                project_trusted: true,
                args: json!({"permission":"full-access"}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            expose(&h);
            global(&h, "CWD", cwd.to_string_lossy().to_string());
            exec(
                &h,
                r#"CH = mare.subagent.spawn({prompt="perform side effect", cwd=CWD,
                no_session=true, permission="full-access"})"#,
            )
            .await;
            let path: String = eval(&h, "return S:children()[1].path").await;
            std::fs::write(control.join("transcript-path"), path).unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(40)).await;
            panic!("crash fixture should have been killed");
        })
        .await;
        return;
    }
    let control = tempfile::tempdir().unwrap();
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "suite::subagents::lifecycle::killed_child_host_leaves_no_false_tool_recovery_evidence",
            "--nocapture",
        ])
        .env(CONTROL, control.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("crash fixture exited early: {status}");
            }
            if control.path().join("transcript-path").exists() && control.path().join("work/side-effect").exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("child did not reach its side effect");
    child.kill().await.unwrap();
    let path = std::fs::read_to_string(control.path().join("transcript-path")).unwrap();
    let entries = mare_store::read_entries(std::path::Path::new(&path)).unwrap();
    assert_eq!(std::fs::read_to_string(control.path().join("work/side-effect")).unwrap(), "written");
    assert!(entries.iter().any(|e| e["type"] == "message"
        && e["message"]["role"] == "assistant"
        && e["message"]["content"].as_array().is_some_and(|c| c.iter().any(|b| b["name"] == "crash_probe"))));
    assert!(!entries.iter().any(|e| e["type"] == "tool_state"));
    assert!(
        !entries
            .iter()
            .any(|e| e["type"] == "custom" && e["kind"].as_str().is_some_and(|k| k.starts_with("agent/request")))
    );
    assert!(!entries.iter().any(|e| e["type"] == "state" && e["state"] == "closed"));
    let _file = mare_store::SessionFile::open_existing(std::path::Path::new(&path), None).unwrap();
}

#[tokio::test]
async fn cancelling_child_clears_its_pending_parent_approval() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "read-only", touch_script("cancelled-child.txt")).await;
        let result: String = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            eval(
                &h,
                r#"
            local asked, result = false, nil
            C.cordis:get("policy"):voter("tool/approval", function()
                asked = true
                mare.task.sleep(60000)
                return { decision = "allow", grant = "allow_session" }
            end, { timeout_ms = 0 })
            C.cordis:on("pipeline/approval-decided", function(ev) result = ev end)
            local child = mare.subagent.spawn({ prompt = "touch", cwd = CWD, no_session = true })
            while not asked do mare.task.sleep(5) end
            child:cancel()
            pcall(child.wait, child)
            while not result do mare.task.sleep(5) end
            return result.decision .. ":" .. result.source
        "#,
            ),
        )
        .await
        .expect("the cancelled approval remained pending");
        assert_eq!(result, "deny:cancelled");
        assert!(!env.cwd.join("cancelled-child.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn core_agent_admission_and_shutdown_cover_unawaited_children() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["subagent", "agents"])
            .faux(json!([{ "text": "done", "delay_ms": 60000 }]))
            .config(json!({"agents":{"max_active":1,"max_depth":1}}))
            .build()
            .await;
        let rejected: bool = eval(
            &h,
            r#"
            CHILD = mare.subagent.spawn({prompt="wait", no_session=true})
            local ok, err = pcall(mare.subagent.spawn, {prompt="over capacity", no_session=true})
            return not ok and tostring(err):find("agent_capacity_limit", 1, true) ~= nil
        "#,
        )
        .await;
        assert!(rejected);
        tokio::time::timeout(std::time::Duration::from_secs(10), h.shutdown()).await.unwrap();
        let closed: bool = eval(
            &h,
            r#"
            local ok, err = pcall(mare.subagent.spawn, {prompt="after close", no_session=true})
            return not ok and tostring(err):find("agent_tree_closed", 1, true) ~= nil
        "#,
        )
        .await;
        assert!(closed);
    })
    .await;
}

#[tokio::test]
async fn shutdown_drains_real_grandchildren_and_child_config_cannot_raise_depth() {
    local(async {
        let env = TestEnv::new().await;
        let pdir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("tree-probe.lua"),
            r#"
          return {name="tree-probe", apply=function(ctx)
            if mare.mode ~= "child" then return end
            local depth = mare.config.probe_depth or 1
            ctx:on("turn/started", function()
              local ok, err = pcall(mare.subagent.spawn, {prompt="descendant", no_session=true,
                config={probe_depth=depth+1, agents={max_active=999,max_depth=999}}})
              if not ok then
                assert(tostring(err):find("agent_depth_limit",1,true))
                assert(mare.fs.write(mare.cwd .. "/depth-rejected", "yes"))
              end
            end)
            ctx:on("app/shutdown", function()
              assert(mare.fs.write(mare.cwd .. "/closed-" .. depth, "yes"))
            end)
          end}
        "#,
        )
        .unwrap();
        let h = env
            .host()
            .builtins(&["subagent", "agents"])
            .faux(json!([{ "text": "done", "delay_ms": 60000 }]))
            .config(json!({"agents":{"max_active":4,"max_depth":2}}))
            .build()
            .await;
        exec(&h, "CHILD = mare.subagent.spawn({prompt='root child',no_session=true})").await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !env.cwd.join("depth-rejected").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), h.shutdown()).await.unwrap();
        assert!(env.cwd.join("closed-1").exists());
        assert!(env.cwd.join("closed-2").exists());
    })
    .await;
}

#[tokio::test]
async fn cancelling_first_real_child_wait_preserves_later_and_repeated_results() {
    local(async {
        let env = TestEnv::new().await;
        let h = env
            .host()
            .builtins(&["subagent", "agents"])
            .faux(json!([{ "text": "child completed", "delay_ms": 200 }]))
            .no_session()
            .build()
            .await;
        let (text, repeated, cancelled): (String, String, bool) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            eval(
                &h,
                r#"
            local child = mare.subagent.spawn({prompt="finish after waiter cancellation", no_session=true})
            local entered = false
            local closed_context
            local first = mare.exec.run({tool="wait-probe"}, function()
                return mare.task.spawn(function()
                    local closing <close> = setmetatable({}, {__close=function()
                        closed_context = (mare.exec.current() or {}).tool
                    end})
                    entered = true
                    return child:wait()
                end)
            end)
            while not entered do mare.task.sleep(1) end
            -- The task runs through child:wait() to its first suspension before this resumes.
            first:abort()
            local first_ok, first_err = pcall(first.wait, first)
            assert(closed_context == "wait-probe", "cancelled waiter closes under its inherited tool context")
            local result = child:wait()
            local again = child:wait()
            return result.text, again.text, not first_ok and tostring(first_err):find("cancel",1,true) ~= nil
            "#,
            ),
        )
        .await
        .expect("a cancelled first waiter must not block later waits");
        assert!(cancelled, "the original waiter was cancelled while the child remained live");
        assert_eq!(text, "child completed");
        assert_eq!(repeated, text);
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn model_subagent_tool_wait_round_trip() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "subagent", "arguments": { "prompt": "child work", "name": "worker-1", "wait": true } }] },
            { "text": "parent done" }
        ]);
        let h = env
            .host().builtins(&["subagent", "agents"])
            .faux(script)
            .config(json!({ "agents": { "max_depth": 1 } }))
            .no_session()
            .build()
            .await;
        let res = h.prompt("delegate", json!({})).await.unwrap();
        assert_eq!(res["text"], "parent done");
        let summary: String = eval(
            &h,
            r#"
            local items = mare.subagent.list()
            assert(#items == 1, "expected 1 spawned subagent, got " .. #items)
            return items[1].name .. ":" .. items[1].status
            "#,
        )
        .await;
        assert_eq!(summary, "worker-1:completed");
        h.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn model_subagent_tool_list_steer_and_cancel() {
    local(async {
        let env = TestEnv::new().await;
        let script = json!([
            { "tool_calls": [{ "name": "subagent_list", "arguments": {} }] },
            { "tool_calls": [{ "name": "subagent_steer", "arguments": { "id": "slow-worker", "text": "please wrap up" } }] },
            { "tool_calls": [{ "name": "subagent_cancel", "arguments": { "id": "slow-worker" } }] },
            { "tool_calls": [{ "name": "subagent_wait", "arguments": { "id": "slow-worker" } }] },
            { "text": "controlled" }
        ]);
        let h = env.host().builtins(&["subagent", "agents"]).faux(script).no_session().build().await;
        exec(
            &h,
            r#"
            SLOW = mare.subagent.spawn({
                prompt = "slow child",
                name = "slow-worker",
                no_session = true,
                config = { plugins = { ["provider-faux"] = { script_json = '[{"text":"slow done","delay_ms":60000}]' } } }
            })
            "#,
        )
        .await;
        let res = h.prompt("control subagent", json!({})).await.unwrap();
        assert_eq!(res["text"], "controlled");
        let status: String = eval(&h, "return mare.subagent.wait('slow-worker').status").await;
        assert_eq!(status, "cancelled");
        h.shutdown().await;
    })
    .await;
}

/// `subagent{wait=true}` returns the child's last non-empty answer and nothing else
/// (agent-loop corpus P0 #8; deepseek-harness packages/subagent/subagent/tests/
/// assistant-output.spec.ts:39, :67; kimi-code session/subagent/runAgentTurn.test.ts:298, :320):
/// not its reasoning, not text it wrote before calling a tool, not the tool's output. Parent and
/// child each run the faux script from its start (separate turn counters); the child cannot
/// nest (max_depth 1), so its first turn's subagent call fails and it goes on with the script.
#[tokio::test]
async fn model_subagent_wait_returns_only_the_childs_last_answer() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("note.txt"), "TOOL-OUTPUT\n").unwrap();
        let script = json!([
            { "tool_calls": [{ "name": "subagent", "arguments": { "prompt": "child work", "name": "w", "wait": true } }] },
            { "thinking": "CHILD-THINKING", "text": "EARLY-TEXT", "tool_calls": [{ "name": "read", "arguments": { "path": "note.txt" } }] },
            { "text": "FINAL-ANSWER" },
            { "text": "parent done" }
        ]);
        let h = env.host().builtins(&["subagent"]).faux(script).config(json!({ "agents": { "max_depth": 1 } })).no_session().build().await;
        expose(&h);
        exec(
            &h,
            r#"SUB = {} C.cordis:on("item/completed", function(ev)
                 local it = ev.item
                 local m = it and it.message
                 if m and m.tool_name == "subagent" then SUB[#SUB + 1] = mare.json.encode(m.content) end
               end)"#,
        )
        .await;
        h.prompt("delegate", json!({})).await.unwrap();
        let results: Vec<String> = eval(&h, "return SUB").await;
        h.shutdown().await;
        assert_eq!(results.len(), 1, "{results:?}");
        let content: Value = serde_json::from_str(&results[0]).unwrap();
        let text = content.as_str().map(str::to_string).unwrap_or_else(|| {
            content.as_array().unwrap().iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("")
        });
        assert_eq!(text, "FINAL-ANSWER", "the subagent result is the child's last answer only: {content}");
    })
    .await;
}
