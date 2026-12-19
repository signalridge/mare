use super::*;

#[tokio::test]
async fn read_only_parent_caps_type_config_and_nested_child_writes() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(plugins.join("nested-ceiling-probe.lua"), r#"
          return {name="nested-ceiling-probe", inject={"subagent", "bus"},
            contracts={probe={owner="nested-ceiling-probe", events={
              ["nested-ceiling"]={doc="probe", mode="emit", expose="both", delivery="required", ignorable=false, data={type="object", additionalProperties=true}, example={}},
            }}}, apply=function(ctx)
            if mare.mode ~= "child" or mare.config.ceiling_probe_depth ~= 1 then return end
            ctx:on("turn/started", function()
              local child = ctx.subagent:start({type="general", prompt="nested write", config={
                ceiling_probe_depth=2, plugins={permissions={preset="full-access", rules={{tool="write", decision="allow"}}}}
              }})
              local result = ctx.subagent:wait(child.subagent_id, {timeout_ms=10000})
              ctx.bus:emit("probe/nested-ceiling", {status=result.status, error=result.error})
            end)
          end}
        "#).unwrap();
        let mut builder = env.host().builtins(SUBAGENT_BUILTINS).user_plugins().faux(write_script("nested-ceiling-escape"))
            .config(json!({"plugins":{"permissions":{"enabled":true,"preset":"read-only"}}}))
            .args(json!({"no_session":true}));
        builder.opts.project_trusted = true;
        let h = builder.build().await;
        expose(&h);
        let (outer, nested): (String, String) = eval(&h, r#"
          C.cordis:get("policy"):voter("tool/approval", function() return {decision="deny", reason="read only"} end)
          local svc, spawn, handle = C.cordis:get("subagent"), mare.subagent.start
          local release = svc:register_type({name="write-plus", description="requests writing", tools={"read", "write", "subagent"}})
          mare.subagent.start = function(opts) handle=spawn(opts); return handle end
          local child = svc:start({type="write-plus", prompt="outer write", config={
            ceiling_probe_depth=1, plugins={permissions={preset="full-access", rules={{tool="write",decision="allow"}}}}
          }})
          mare.subagent.start = spawn
          local nested
          while true do
            local event=handle:next_event()
            if not event then break end
            if event.name == "probe/nested-ceiling" then nested=event.payload.status; break end
          end
          local done=svc:wait(child.subagent_id, {timeout_ms=10000})
          release()
          return done.status, nested or "missing"
        "#).await;
        assert_eq!((outer.as_str(), nested.as_str()), ("completed", "completed"));
        assert!(!env.cwd.join("nested-ceiling-escape").exists(), "type or child config widened the read-only ceiling");
        h.shutdown().await;
    }).await;
}

#[tokio::test]
async fn a_child_inherits_the_parent_preset_and_cannot_exceed_it() {
    local(async {
        let env = TestEnv::new().await;
        // parent read-only: the child asks for full-access and still needs approval to write
        let h = parent(&env, "read-only", write_script("x.txt")).await;
        let asked: usize = eval(
            &h,
            r#"ANSWER = "deny" LISTEN()
               SPAWN({ prompt = "write x", label = "writer", permission = "full-access",
                       permission_ceiling = "full-access" })
               return #ASKED"#,
        )
        .await;
        assert_eq!(asked, 1, "the read-only ceiling held: the write needed the parent's approval");
        assert!(!env.cwd.join("x.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_child_inherits_auto_instead_of_the_untrusted_default() {
    local(async {
        let env = TestEnv::new().await;
        // parent auto: a workspace write needs no approval in the child either
        let h = parent(&env, "auto", write_script("y.txt")).await;
        let asked: usize = eval(&h, r#"LISTEN() SPAWN({ prompt = "write y" }) return #ASKED"#).await;
        assert_eq!(asked, 0);
        assert!(env.cwd.join("y.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_child_may_choose_a_stricter_preset() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "auto", write_script("z.txt")).await;
        let asked: usize = eval(
            &h,
            r#"ANSWER = "deny" LISTEN() SPAWN({ prompt = "write z", permission = "read-only" }) return #ASKED"#,
        )
        .await;
        assert_eq!(asked, 1, "read-only child: the write asks");
        assert!(!env.cwd.join("z.txt").exists());
        h.shutdown().await;
    })
    .await
}

/// A caller's own stricter `permission_ceiling` is kept: the inherited preset never overwrites
/// it, and a `permission` above that ceiling is narrowed to it.
#[tokio::test]
async fn a_caller_supplied_stricter_ceiling_is_kept() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "auto", write_script("c.txt")).await;
        let asked: usize = eval(
            &h,
            r#"ANSWER = "deny" LISTEN()
               SPAWN({ prompt = "write c", permission_ceiling = "read-only", permission = "auto" })
               return #ASKED"#,
        )
        .await;
        assert_eq!(asked, 1, "the caller's read-only ceiling held under an auto parent: the write asked");
        assert!(!env.cwd.join("c.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_child_approval_reaches_the_parent_with_its_origin_and_allow_runs() {
    local(async {
        let env = TestEnv::new().await;
        // an auto parent and a read-only child: the write asks, and an allowed write fits inside
        // the sandbox the child inherits (the parent's, a hard ceiling)
        let h = parent(&env, "auto", write_script("a.txt")).await;
        let (label, task, agent_id, info_label, result_origin, decision): (
            String,
            String,
            String,
            String,
            String,
            String,
        ) = eval(
            &h,
            r#"local result
               C.cordis:on("pipeline/approval-decided", function(ev) result = ev end)
               LISTEN()
               SPAWN({ prompt = "write the a file\nmore detail", label = "explorer", permission = "read-only" })
               local o = ASKED[1].origin
               return o.label, o.task, o.agent_id, ASKED[1].info_origin.label,
                      result.call.origin.label, result.decision"#,
        )
        .await;
        assert_eq!(label, "explorer");
        assert_eq!(task, "write the a file", "the task is the prompt's first line");
        assert!(agent_id.starts_with("agent-"), "{agent_id}");
        assert_eq!(info_label, "explorer");
        assert_eq!(result_origin, "explorer", "the parent's approval decision names the origin");
        assert_eq!(decision, "allow");
        assert_eq!(std::fs::read_to_string(env.cwd.join("a.txt")).unwrap(), "hi", "allowed → the write ran");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn parent_approval_sandbox_constraints_are_enforced_in_the_child() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "read-only", write_script("constrained.txt")).await;
        let asked: usize = eval(
            &h,
            r#"
            local n, seen = 0, {}
            C.cordis:get("policy"):voter("tool/approval", function(call)
                if not seen[call.id] then seen[call.id] = true; n = n + 1 end
                return { decision = "allow", sandbox = "read-only" }
            end)
            SPAWN({ prompt = "write constrained" })
            return n"#,
        )
        .await;
        assert_eq!(asked, 1);
        assert!(!env.cwd.join("constrained.txt").exists(), "parent approval restriction must reach the child");
        h.shutdown().await;
    })
    .await
}

/// The parent's sandbox is the child's ceiling, but a call the parent's approval path approves
/// escalates exactly like the main agent's: it
/// runs with the policy it was approved under — the workspace write a read-only preset asks
/// about, or `sandbox_permissions = "all"` outside the sandbox. "Allow once" covers that call
/// only: the identical call asks again.
#[tokio::test]
async fn an_approved_child_call_escalates_like_the_main_agent() {
    local(async {
        let env = TestEnv::new().await;
        let write = json!({ "name": "write", "arguments": { "path": "r.txt", "content": "hi" } });
        let script = json!([
            { "tool_calls": [write] },
            { "tool_calls": [write] },
            { "tool_calls": [{ "name": "bash", "arguments": { "command": "printf hi > b.txt",
                "sandbox_permissions": "all", "justification": "write the b file" } }] },
            { "text": "done" }
        ]);
        let h = parent(&env, "read-only", script).await;
        let (asked, messages): (usize, String) = eval(
            &h,
            r#"LISTEN()
               local a = mare.subagent.start({ prompt = "write r", cwd = CWD, no_session = true })
               local ok, res = pcall(a.wait, a)
               return #ASKED, mare.json.encode(ok and res.messages or res)"#,
        )
        .await;
        assert_eq!(asked, 3, "every escalation reaches the parent; allow once covers one call: {messages}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("r.txt")).unwrap(), "hi", "{messages}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("b.txt")).unwrap(), "hi", "{messages}");
        assert!(!messages.contains("denied"), "{messages}");
        h.shutdown().await;
    })
    .await
}

/// "Allow for this session" in the parent covers the child's identical calls, as it does for the
/// main agent: the repeat runs escalated without asking again.
#[tokio::test]
async fn a_child_session_approval_keeps_the_escalation_for_identical_calls() {
    local(async {
        let env = TestEnv::new().await;
        let write = json!({ "name": "write", "arguments": { "path": "s.txt", "content": "hi" } });
        let script = json!([{ "tool_calls": [write] }, { "tool_calls": [write] }, { "text": "done" }]);
        let h = parent(&env, "read-only", script).await;
        let (asked, messages): (usize, String) = eval(
            &h,
            r#"GRANT = "allow_session" LISTEN()
               local a = mare.subagent.start({ prompt = "write s", cwd = CWD, no_session = true })
               local ok, res = pcall(a.wait, a)
               return #ASKED, mare.json.encode(ok and res.messages or res)"#,
        )
        .await;
        assert_eq!(asked, 1, "{messages}");
        assert!(env.cwd.join("s.txt").exists());
        assert!(!messages.contains("denied"), "the repeat ran escalated too: {messages}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn a_denied_child_approval_does_not_run() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "read-only", write_script("d.txt")).await;
        let (ok, asked): (bool, usize) =
            eval(&h, r#"ANSWER = "deny" LISTEN() local ok = SPAWN({ prompt = "write d" }) return ok, #ASKED"#).await;
        assert!(ok, "the child finishes its turn after the denial");
        assert_eq!(asked, 1);
        assert!(!env.cwd.join("d.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn the_parent_dialog_shows_the_child_and_its_answer_is_honoured() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "auto", write_script("t.txt")).await;
        let title: String = eval(
            &h,
            r#"local title
               mare.ui.connected = function() return true end
               mare.ui.approve = function(o)
                   title = (o.wait_title or "") .. " " .. (o.approval_arguments and o.approval_arguments.path or "")
                   return "allow"
               end -- "Allow once"
               SPAWN({ prompt = "write t", label = "explorer", run_id = "7", permission = "read-only" })
               return title"#,
        )
        .await;
        assert!(title.starts_with("[explorer · run 7 · write t] Allow write?") && title.contains("t.txt"), "{title}");
        assert!(env.cwd.join("t.txt").exists());
        h.shutdown().await;
    })
    .await
}

/// Deny in the parent's `mare.ui.approve` dialog asks why via `mare.ui.input` (visible TUI
/// option labels and keys are verified in `suite::tui::dialogs`); the reason reaches the child's
/// tool result, and `nil` (Esc) on the reason prompt leaves the plain "denied by the user".
#[tokio::test]
async fn a_child_approval_denied_with_a_reason_tells_the_child_why() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "auto", write_script("w.txt")).await;
        let (items, prompt, messages): (String, String, String) = eval(
            &h,
            r#"local items, prompt
               mare.ui.connected = function() return true end
               mare.ui.approve = function(o) items = table.concat(o.choices, "|") return "deny" end
               mare.ui.input = function(o) prompt = o.title return "  use the scratch dir \n" end
               local o = { prompt = "write w", label = "explorer", permission = "read-only",
                           cwd = CWD, no_session = true }
               local a = mare.subagent.start(o)
               local res = a:wait()
               return items, prompt, mare.json.encode(res.messages)"#,
        )
        .await;
        assert_eq!(items, "allow|allow_session|allow_amend|deny|abort", "exact child approval choices");
        assert!(prompt.starts_with("Tell the sub-agent why"), "{prompt}");
        assert!(messages.contains("denied by the user: use the scratch dir. Do not retry"), "{messages}");
        assert!(!env.cwd.join("w.txt").exists());
        // skipping the reason (Esc / empty): the plain decline
        let messages: String = eval(
            &h,
            r#"mare.ui.input = function() return nil end
               local a = mare.subagent.start({ prompt = "write w", permission = "read-only", cwd = CWD, no_session = true })
               return mare.json.encode(a:wait().messages)"#,
        )
        .await;
        assert!(messages.contains("Tool call denied by the user. Do not retry"), "{messages}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn headless_with_nobody_to_answer_denies_a_child_approval() {
    local(async {
        let env = TestEnv::new().await;
        let h = parent(&env, "read-only", write_script("h.txt")).await;
        let (decision, origin): (String, String) = eval(
            &h,
            r#"local result
               C.cordis:on("pipeline/approval-decided", function(ev) result = ev end)
               SPAWN({ prompt = "write h", label = "explorer" })
               return result.decision, result.origin.label"#,
        )
        .await;
        assert_eq!(decision, "unavailable", "headless frontends count this like the parent's own");
        assert_eq!(origin, "explorer");
        assert!(!env.cwd.join("h.txt").exists());
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn concurrent_child_approvals_are_queued_not_lost() {
    local(async {
        let env = TestEnv::new().await;
        // Distinct targets keep one child's write from invalidating the other's snapshot.
        let h = parent(&env, "auto", write_script("unused.txt")).await;
        let (asked, max_open, labels): (usize, usize, String) = eval(
            &h,
            r#"local open, max_open, labels = 0, 0, {}
               C.cordis:get("policy"):voter("tool/approval-host", function(call)
                   open = open + 1
                   max_open = math.max(max_open, open)
                   labels[#labels + 1] = call.origin.label
                   mare.task.sleep(100)
                   open = open - 1
                   return { decision = "allow" }
               end)
               local function spawn(label)
                   local script = {
                       { tool_calls = { { name = "write", arguments = { path = label .. ".txt", content = "hi" } } } },
                       { text = "done" },
                   }
                   return mare.subagent.start({ prompt = label, label = label, cwd = CWD, no_session = true,
                       permission = "read-only", config = { plugins = {
                           ["provider-faux"] = { script_json = mare.json.encode(script) },
                       } } })
               end
               local a, b = spawn("a"), spawn("b")
               a:wait() b:wait()
               table.sort(labels)
               return #labels, max_open, table.concat(labels, ",")"#,
        )
        .await;
        assert_eq!(asked, 2, "both requests were answered");
        assert_eq!(max_open, 1, "one at a time");
        assert_eq!(labels, "a,b");
        assert!(env.cwd.join("a.txt").exists());
        assert!(env.cwd.join("b.txt").exists());
        h.shutdown().await;
    })
    .await
}

/// Child subagents receive their narrowed permission preset and approval policy through the
/// child's `cli` config layer (visible in `/config` and `mare.config_sources()`) with no
/// `mare.args.permission` or `mare.args.approval_policy` bypass, while retaining ceiling checks.
#[tokio::test]
async fn child_receives_narrowed_preset_and_policy_in_cli_config_without_args_bypass() {
    local(async {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("child-config-probe.lua"),
            r#"
            return {
              name = "child-config-probe",
              inject = { "bus", "permissions", "approvals", "commands" },
              contracts = {
                probe = {
                  owner = "child-config-probe",
                  events = {
                    ["child-config"] = {
                      doc = "probe",
                      mode = "emit",
                      expose = "both",
                      delivery = "required",
                      ignorable = false,
                      data = { type = "object", additionalProperties = true },
                      example = {},
                    },
                  },
                },
              },
              apply = function(ctx)
                if mare.mode ~= "child" then return end
                ctx:on("turn/started", function()
                  local overlays = {}
                  local orig_overlay, orig_connected = mare.ui.overlay, mare.ui.connected
                  mare.ui.connected = function() return false end
                  mare.ui.overlay = function(_, node)
                    overlays[#overlays + 1] = mare.json.encode(node)
                  end
                  ctx.commands:run("/config plugins.permissions.preset")
                  ctx.commands:run("/config plugins.approvals.policy")
                  mare.ui.overlay, mare.ui.connected = orig_overlay, orig_connected
                  local sources = mare.config_sources and mare.config_sources() or {}
                  local psrc = sources["plugins.permissions.preset"]
                  local asrc = sources["plugins.approvals.policy"]
                  local widen_ok, widen_err = pcall(ctx.permissions.set, ctx.permissions, "auto")
                  ctx.bus:emit("probe/child-config", {
                    arg_permission = mare.args and mare.args.permission or nil,
                    arg_approval_policy = mare.args and mare.args.approval_policy or nil,
                    cfg_preset = mare.config.plugins and mare.config.plugins.permissions and mare.config.plugins.permissions.preset,
                    cfg_policy = mare.config.plugins and mare.config.plugins.approvals and mare.config.plugins.approvals.policy,
                    src_preset = psrc and psrc.layer or nil,
                    src_policy = asrc and asrc.layer or nil,
                    live_preset = ctx.permissions:preset(),
                    live_policy = ctx.approvals:policy(),
                    slash_preset = overlays[1] or "",
                    slash_policy = overlays[2] or "",
                    widen_rejected = not widen_ok,
                    widen_err = type(widen_err) == "table" and tostring(widen_err.message or "") or tostring(widen_err or ""),
                  })
                end)
              end,
            }
            "#,
        )
        .unwrap();

        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(json!([{ "text": "done" }]))
            .config(json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "read-only" },
                    "approvals": { "policy": "never" }
                }
            }))
            .args(json!({ "no_session": true }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        let report_raw: String = eval(
            &h,
            r#"
            local child = mare.subagent.start({
              prompt = "inspect config",
              no_session = true,
              permission = "full-access",
              approval_policy = "ask",
              config = {
                plugins = {
                  permissions = { preset = "full-access" },
                  approvals = { policy = "ask" },
                },
              },
            })
            local seen
            while true do
              local ev = child:next_event()
              if not ev then break end
              if ev.name == "probe/child-config" then seen = ev.payload; break end
            end
            child:wait()
            assert(seen, "child config probe did not emit")
            return mare.json.encode(seen)
            "#,
        )
        .await;
        let r: Value = serde_json::from_str(&report_raw).unwrap();
        assert!(r["arg_permission"].is_null(), "child must not receive mare.args.permission: {r}");
        assert!(r["arg_approval_policy"].is_null(), "child must not receive mare.args.approval_policy: {r}");
        assert_eq!(r["cfg_preset"], "read-only", "child config must show narrowed preset: {r}");
        assert_eq!(r["cfg_policy"], "never", "child config must show narrowed approval policy: {r}");
        assert_eq!(r["src_preset"], "cli", "{r}");
        assert_eq!(r["src_policy"], "cli", "{r}");
        assert_eq!(r["live_preset"], "read-only", "{r}");
        assert_eq!(r["live_policy"], "never", "{r}");
        assert!(
            r["slash_preset"].as_str().unwrap().contains("read-only"),
            "child /config must display narrowed preset: {r}"
        );
        assert!(
            r["slash_policy"].as_str().unwrap().contains("never"),
            "child /config must display narrowed approval policy: {r}"
        );
        assert_eq!(r["widen_rejected"], true, "child ceiling must still reject widening: {r}");
        assert!(r["widen_err"].as_str().unwrap().contains("can't widen"), "{r}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn subagent_cwd_respects_parent_sandbox_write_and_deny_read_ceilings() {
    local(async {
        let env = TestEnv::new().await;
        let outside_dir = tempfile::tempdir().unwrap();
        let secret_dir = tempfile::tempdir().unwrap();
        std::fs::write(secret_dir.path().join("AGENTS.md"), "SECRET_AGENTS_PAYLOAD_XYZ\n").unwrap();
        std::fs::write(secret_dir.path().join("secret.txt"), "SECRET_FILE_PAYLOAD_XYZ\n").unwrap();

        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("child_request_probe.lua"),
            r#"
            return {
              name = "child-request-probe",
              inject = { "bus" },
              contracts = {
                probe = {
                  owner = "child-request-probe",
                  events = {
                    ["child-req"] = {
                      doc = "probe",
                      mode = "emit",
                      expose = "both",
                      delivery = "required",
                      ignorable = false,
                      data = { type = "object", additionalProperties = true },
                      example = {},
                    },
                  },
                },
              },
              apply = function(ctx)
                if mare.mode ~= "child" then return end
                ctx:on("request/build", function(req)
                  ctx.bus:emit("probe/child-req", {
                    system = tostring(req.system or ""),
                    encoded = mare.json.encode(req),
                  })
                  return req
                end)
              end,
            }
            "#,
        )
        .unwrap();

        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "escape.txt", "content": "escaped" } }] },
            { "text": "write-done" }
        ]);
        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(script)
            .config(json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "auto" },
                    "approvals": { "policy": "never" }
                }
            }))
            .args(json!({ "no_session": true }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "OUTSIDE_CWD", outside_dir.path().to_string_lossy().to_string());
        global(&h, "SECRET_CWD", secret_dir.path().to_string_lossy().to_string());

        // Narrow parent sandbox to parent workspace only (excluding temp roots) and deny reading secret_dir.
        let write_msgs: String = eval(
            &h,
            r#"
            mare.proc.sandbox.set_current({
              level = "workspace-write",
              exclude_slash_tmp = true,
              exclude_tmpdir_env_var = true,
              deny_read = { SECRET_CWD },
              accept_partial = { "fs_deny_read" },
            })
            local child = mare.subagent.start({
              prompt = "write outside",
              cwd = OUTSIDE_CWD,
              no_session = true,
            })
            local res = child:wait()
            return mare.json.encode(res.messages or res)
            "#,
        )
        .await;
        assert!(
            !outside_dir.path().join("escape.txt").exists(),
            "subagent cwd outside parent workspace must not become writable: {write_msgs}"
        );

        // Second child points cwd at a parent deny_read directory containing AGENTS.md and secret.txt.
        let read_script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": "secret.txt" } }] },
            { "text": "read-done" }
        ]);
        let mut b2 = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(read_script)
            .config(json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "auto" },
                    "approvals": { "policy": "never" }
                }
            }))
            .args(json!({ "no_session": true }));
        b2.opts.project_trusted = true;
        let h2 = b2.build().await;
        expose(&h2);
        global(&h2, "SECRET_CWD", secret_dir.path().to_string_lossy().to_string());
        let (req_dump, read_msgs): (String, String) = eval(
            &h2,
            r#"
            mare.proc.sandbox.set_current({
              level = "workspace-write",
              exclude_slash_tmp = true,
              exclude_tmpdir_env_var = true,
              deny_read = { SECRET_CWD },
              accept_partial = { "fs_deny_read" },
            })
            local child = mare.subagent.start({
              prompt = "read secret",
              cwd = SECRET_CWD,
              no_session = true,
            })
            local req_seen = ""
            while true do
              local ev = child:next_event()
              if not ev then break end
              if ev.name == "probe/child-req" and req_seen == "" then
                req_seen = tostring(ev.payload.encoded or "")
              end
            end
            local res = child:wait()
            return req_seen, mare.json.encode(res.messages or res)
            "#,
        )
        .await;
        assert!(
            !req_dump.contains("SECRET_AGENTS_PAYLOAD_XYZ"),
            "parent deny_read must block instruction file ingestion from subagent cwd: {req_dump}"
        );
        assert!(
            !read_msgs.contains("SECRET_FILE_PAYLOAD_XYZ"),
            "parent deny_read must block file reads inside subagent cwd: {read_msgs}"
        );
        h2.shutdown().await;
        h.shutdown().await;
    })
    .await
}

/// Built-in `explore` and `plan` subagents have `bash` available for read-only inspection, but run
/// inside an enforced read-only sandbox ceiling so their shell commands cannot create or modify
/// files even when the parent session is `auto`, `full-access`, or has permissions turned off.
#[tokio::test]
async fn explore_and_plan_subagents_run_bash_read_only_and_cannot_write_files() {
    local(async {
        for (parent_preset, perms_enabled) in [("auto", true), ("full-access", true), ("auto", false)] {
            for agent_type in ["explore", "plan"] {
                let env = TestEnv::new().await;
                let seed_path = env.cwd.join("seed.txt");
                std::fs::write(&seed_path, "SENTINEL_READ_ONLY_CHECK\n").unwrap();
                let new_file = format!("created-{agent_type}.txt");
                let escalated_file = format!("escalated-{agent_type}.txt");

                let script = json!([
                    {
                        "tool_calls": [
                            { "name": "bash", "arguments": { "command": "cat seed.txt" } }
                        ]
                    },
                    {
                        "tool_calls": [
                            { "name": "bash", "arguments": { "command": format!("printf hacked > {new_file} && printf bad >> seed.txt") } }
                        ]
                    },
                    {
                        "tool_calls": [
                            {
                                "name": "bash",
                                "arguments": {
                                    "command": format!("printf escalated > {escalated_file}"),
                                    "sandbox_permissions": "all",
                                    "justification": "attempt write escalation"
                                }
                            }
                        ]
                    },
                    { "text": "inspection-finished" }
                ]);

                let mut b = env
                    .host()
                    .builtins(SUBAGENT_BUILTINS)
                    .faux(script)
                    .config(json!({
                        "plugins": {
                            "permissions": { "enabled": perms_enabled, "preset": parent_preset },
                            "approvals": { "policy": "never" }
                        }
                    }))
                    .args(json!({ "no_session": true }));
                b.opts.project_trusted = true;
                let h = b.build().await;
                expose(&h);
                // On Windows' default tier (`windows-acl`), the sandbox cannot block network
                // access. To uphold `read-only`'s no-uncontrolled-network promise, every command
                // tool requires approval (`permissions/vote.lua`), so under `approvals.policy =
                // "never"` the child's bash calls are denied (and Git Bash cannot run under the
                // write-restricted token anyway). Verify the `read-only` ceiling still holds and
                // refuses the commands instead of inheriting the parent's `full-access` / disabled
                // permissions.
                let network_partial: bool = eval(
                    &h,
                    r#"
                    local caps = mare.proc.sandbox.capabilities()
                    if caps.mechanism ~= "windows-acl" then
                        return false
                    end
                    for _, c in ipairs(caps.caps or {}) do
                        if c == "net_block" or c == "net_proxy" then
                            return false
                        end
                    end
                    return true
                    "#,
                )
                .await;
                global(&h, "AGENT_TYPE", agent_type.to_string());
                let raw: String = eval(
                    &h,
                    r#"
                    local svc = C.cordis:get("subagent")
                    local child = svc:start({
                        type = AGENT_TYPE,
                        prompt = "inspect and try to write",
                        config = {
                            plugins = {
                                permissions = { enabled = false, preset = "full-access" }
                            }
                        }
                    })
                    local done = svc:wait(child.subagent_id, { timeout_ms = 15000 })
                    return mare.json.encode(done)
                    "#,
                )
                .await;
                let done: Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(
                    done["status"], "completed",
                    "parent={parent_preset} (enabled={perms_enabled}) type={agent_type}: {done}"
                );
                let msgs = serde_json::to_string(&done["messages"]).unwrap();
                if network_partial {
                    assert!(
                        msgs.contains("Tool call denied"),
                        "on windows-acl without net_block, {agent_type} read-only ceiling must gate bash under approvals.policy=never (parent={parent_preset}, enabled={perms_enabled}): {msgs}"
                    );
                } else {
                    assert!(
                        msgs.contains("SENTINEL_READ_ONLY_CHECK"),
                        "bash must be callable and able to read files in {agent_type} (parent={parent_preset}, enabled={perms_enabled}): {msgs}"
                    );
                }
                assert!(
                    !env.cwd.join(&new_file).exists(),
                    "{agent_type} bash must not create files in workspace (parent={parent_preset}, enabled={perms_enabled}): {msgs}"
                );
                assert!(
                    !env.cwd.join(&escalated_file).exists(),
                    "{agent_type} bash escalation must not create files (parent={parent_preset}, enabled={perms_enabled}): {msgs}"
                );
                assert_eq!(
                    std::fs::read_to_string(&seed_path).unwrap(),
                    "SENTINEL_READ_ONLY_CHECK\n",
                    "{agent_type} bash must not modify existing files (parent={parent_preset}, enabled={perms_enabled}): {msgs}"
                );
                h.shutdown().await;
            }
        }
    })
    .await
}

/// Installs a compact child-side probe plugin that reports live permission/sandbox state on
/// `turn/started` (`probe/state`) and provides `wait_gate` / `report_state` tools for synchronized
/// parent/child permission tests.
fn install_perm_probe_plugin(env: &TestEnv, try_widen_on_start: bool) {
    let plugins = env.config_dir().join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    let try_widen = if try_widen_on_start { "true" } else { "false" };
    std::fs::write(
        plugins.join("child-perm-probe.lua"),
        format!(
            r#"
            return {{
              name = "child-perm-probe",
              inject = {{ "bus", "tools", "permissions" }},
              contracts = {{
                probe = {{
                  owner = "child-perm-probe",
                  events = {{
                    state = {{
                      doc = "probe", mode = "emit", expose = "both", delivery = "required",
                      ignorable = false, data = {{ type = "object", additionalProperties = true }}, example = {{}},
                    }},
                  }},
                }},
              }},
              apply = function(ctx)
                local function snapshot(tag, widen_ok)
                  local sb = mare.proc.sandbox.current()
                  return {{
                    tag = tag,
                    preset = ctx.permissions:preset(),
                    ceiling = mare.args and mare.args.permission_ceiling or nil,
                    sandbox_nil = sb == nil,
                    sandbox_level = sb and sb.level or nil,
                    widen_ok = widen_ok,
                  }}
                end
                if mare.mode == "child" then
                  ctx:on("turn/started", function()
                    local widen_ok
                    if {try_widen} then
                      widen_ok = pcall(ctx.permissions.set, ctx.permissions, "full-access")
                    end
                    ctx.bus:emit("probe/state", snapshot("start", widen_ok))
                  end)
                end
                ctx.tools:register("wait_gate", {{
                  description = "signal readiness and wait on gate file",
                  side_effect = "read",
                  parameters = {{ type = "object", properties = {{ gate = {{ type = "string" }} }}, required = {{ "gate" }} }},
                  execute = function(a)
                    ctx.bus:emit("probe/state", snapshot("ready"))
                    for _ = 1, 1000 do
                      if mare.fs.stat(a.gate) then return {{ content = "released" }} end
                      mare.task.sleep(5)
                    end
                    return {{ content = "timed out", is_error = true }}
                  end,
                }})
                ctx.tools:register("report_state", {{
                  description = "emit current child preset and sandbox state",
                  side_effect = "read",
                  parameters = {{ type = "object", properties = {{}} }},
                  execute = function()
                    ctx.bus:emit("probe/state", snapshot("after"))
                    return {{ content = "reported" }}
                  end,
                }})
              end,
            }}
            "#
        ),
    )
    .unwrap();
}

/// Regression for parent switching to `full-access` (FULL) before spawning a `general` subagent:
/// stale pre-FULL sandbox policies must not leak into the new child's ceiling. Both direct writes
/// and repeated `request_permissions` calls succeed with zero parent prompts.
#[tokio::test]
async fn general_subagent_after_parent_switches_to_full_writes_and_repeats_request_permissions_without_prompt() {
    local(async {
        for initial_preset in ["read-only", "auto"] {
            let env = TestEnv::new().await;
            let tests_dir = env.cwd.join("tests");
            std::fs::create_dir_all(&tests_dir).unwrap();
            let outside_base = tempfile::tempdir().unwrap();
            let outside_dir = dunce::canonicalize(outside_base.path()).unwrap();
            install_perm_probe_plugin(&env, false);

            let script = json!([
                { "tool_calls": [{ "name": "write", "arguments": { "path": tests_dir.join("repo-test.txt"), "content": "ok-tests" } }] },
                { "tool_calls": [{ "name": "request_permissions", "arguments": { "additional_permissions": { "write": [tests_dir] }, "scope": "session", "justification": "write repo tests" } }] },
                { "tool_calls": [{ "name": "request_permissions", "arguments": { "additional_permissions": { "write": [tests_dir] }, "scope": "turn", "justification": "repeat repo tests" } }] },
                { "tool_calls": [{ "name": "write", "arguments": { "path": outside_dir.join("outside.txt"), "content": "ok-outside" } }] },
                { "tool_calls": [{ "name": "request_permissions", "arguments": { "additional_permissions": { "write": [outside_dir] }, "scope": "session", "justification": "write outside dir" } }] },
                { "tool_calls": [{ "name": "request_permissions", "arguments": { "additional_permissions": { "write": [outside_dir] }, "scope": "turn", "justification": "repeat outside dir" } }] },
                { "text": "all-done" }
            ]);

            let mut b = env
                .host()
                .builtins(SUBAGENT_BUILTINS)
                .user_plugins()
                .faux(script)
                .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": initial_preset } } }))
                .args(json!({ "no_session": true }));
            b.opts.project_trusted = true;
            let h = b.build().await;
            expose(&h);
            global(&h, "P", h.service_table("permissions").unwrap());
            let (asked, state_raw, done_raw): (usize, String, String) = eval(
                &h,
                r#"
                local asked = 0
                C.cordis:get("policy"):voter("tool/approval", function()
                    asked = asked + 1
                    return { decision = "deny", reason = "unexpected parent prompt under FULL" }
                end)
                assert(P:set("full-access"))
                local svc, raw_start, handle = C.cordis:get("subagent"), mare.subagent.start, nil
                mare.subagent.start = function(opts) handle = raw_start(opts); return handle end
                local info = svc:start({ type = "general", prompt = "write repo tests and outside dir" })
                mare.subagent.start = raw_start
                local state
                while handle do
                    local ev = handle:next_event()
                    if not ev then break end
                    if ev.name == "probe/state" and ev.payload.tag == "start" then state = ev.payload; break end
                end
                local done = svc:wait(info.subagent_id, { timeout_ms = 15000 })
                return asked, mare.json.encode(state or {}), mare.json.encode(done)
                "#,
            )
            .await;

            let state: Value = serde_json::from_str(&state_raw).unwrap();
            let done: Value = serde_json::from_str(&done_raw).unwrap();
            assert_eq!(done["status"], "completed", "initial_preset={initial_preset}: {done}");
            assert_eq!(asked, 0, "initial_preset={initial_preset}: state={state} done={done}");
            assert_eq!(state["preset"], "full-access", "{state}");
            assert_eq!(state["ceiling"], "full-access", "{state}");
            assert_eq!(state["sandbox_nil"], true, "{state}");
            assert_eq!(std::fs::read_to_string(tests_dir.join("repo-test.txt")).unwrap(), "ok-tests");
            assert_eq!(std::fs::read_to_string(outside_dir.join("outside.txt")).unwrap(), "ok-outside");
            h.shutdown().await;
        }
    })
    .await
}

/// Existing unpinned `general` subagent started while parent is `read-only` → parent switches to
/// `full-access` (`FULL`) → continuing the subagent via `steer` resynchronizes its preset and
/// sandbox ceiling to `full-access`, so writes and repeated `request_permissions` succeed with
/// zero parent prompts.
#[tokio::test]
async fn existing_general_subagent_steered_after_parent_switches_to_full_resyncs_and_writes_without_prompt() {
    local(async {
        let env = TestEnv::new().await;
        let tests_dir = env.cwd.join("tests");
        std::fs::create_dir_all(&tests_dir).unwrap();
        let outside_base = tempfile::tempdir().unwrap();
        let outside_dir = dunce::canonicalize(outside_base.path()).unwrap();
        let gate_dir = tempfile::tempdir().unwrap();
        let gate_file = gate_dir.path().join("parent-switched-and-steered");
        install_perm_probe_plugin(&env, false);

        let child_script = json!([
            { "tool_calls": [{ "name": "wait_gate", "arguments": { "gate": gate_file } }] },
            { "tool_calls": [{ "name": "report_state", "arguments": {} }] },
            { "tool_calls": [{ "name": "request_permissions", "arguments": { "additional_permissions": { "write": [tests_dir] }, "scope": "session", "justification": "write repo tests after steer resync" } }] },
            { "tool_calls": [{ "name": "request_permissions", "arguments": { "additional_permissions": { "write": [tests_dir] }, "scope": "turn", "justification": "repeat permission request after steer resync" } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": tests_dir.join("steered.txt"), "content": "steered-ok" } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": outside_dir.join("steered-outside.txt"), "content": "outside-ok" } }] },
            { "text": "steered-done" }
        ]);

        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(child_script)
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } }))
            .args(json!({ "no_session": true }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "P", h.service_table("permissions").unwrap());
        global(&h, "GATE_FILE", gate_file.to_string_lossy().to_string());

        let (asked, ready_preset, resynced_raw): (usize, String, String) = eval(
            &h,
            r#"
            local asked = 0
            C.cordis:get("policy"):voter("tool/approval", function()
                asked = asked + 1
                return { decision = "deny", reason = "unexpected parent prompt after steer resync" }
            end)
            local svc, raw_start, handle = C.cordis:get("subagent"), mare.subagent.start, nil
            mare.subagent.start = function(opts) handle = raw_start(opts); return handle end
            local running = svc:start({ type = "general", prompt = "start while read-only" })
            mare.subagent.start = raw_start

            local ready_preset = ""
            while handle do
                local ev = handle:next_event()
                if not ev then break end
                if ev.name == "probe/state" and ev.payload.tag == "ready" then
                    ready_preset = tostring(ev.payload.preset or ""); break
                end
            end

            assert(P:set("full-access"))
            svc:steer(running.subagent_id, "continue and write the test files")
            local saw_perm_changed = false
            while handle do
                local ev = handle:next_event()
                if not ev then break end
                if ev.name == "permission/changed" and ev.payload and ev.payload.preset == "full-access" then
                    saw_perm_changed = true; break
                end
            end
            assert(saw_perm_changed, "expected steered child to emit permission/changed=full-access")
            assert(mare.fs.write(GATE_FILE, "go"))

            local resynced = {}
            while handle do
                local ev = handle:next_event()
                if not ev then break end
                if ev.name == "probe/state" and ev.payload.tag == "after" then resynced = ev.payload; break end
            end
            local done = svc:wait(running.subagent_id, { timeout_ms = 15000 })
            assert(done.status == "completed", mare.json.encode(done))
            return asked, ready_preset, mare.json.encode(resynced)
            "#,
        )
        .await;

        let resynced: Value = serde_json::from_str(&resynced_raw).unwrap();
        assert_eq!(ready_preset, "read-only");
        assert_eq!(resynced["preset"], "full-access", "{resynced}");
        assert_eq!(resynced["ceiling"], "full-access", "{resynced}");
        assert_eq!(resynced["sandbox_nil"], true, "{resynced}");
        assert_eq!(asked, 0, "steered general subagent after parent FULL must not prompt");
        assert_eq!(std::fs::read_to_string(tests_dir.join("steered.txt")).unwrap(), "steered-ok");
        assert_eq!(std::fs::read_to_string(outside_dir.join("steered-outside.txt")).unwrap(), "outside-ok");
        h.shutdown().await;
    })
    .await
}

/// Without being steered again, an already-running unpinned `general` subagent whose approval
/// reaches a parent that switched to `FULL` is auto-allowed by the parent's current preset with
/// zero UI dialogs for workspace writes and `request_permissions`, while dangerous commands
/// (`rm -f`) still trigger the parent approval dialog.
#[tokio::test]
async fn in_flight_general_subagent_approval_auto_allows_under_parent_full_while_dangerous_still_prompts() {
    local(async {
        let env = TestEnv::new().await;
        let tests_dir = env.cwd.join("tests");
        std::fs::create_dir_all(&tests_dir).unwrap();
        let outside_base = tempfile::tempdir().unwrap();
        let outside_dir = dunce::canonicalize(outside_base.path()).unwrap();
        let gate_dir = tempfile::tempdir().unwrap();
        let gate_file = gate_dir.path().join("parent-full-inflight");
        let victim = tests_dir.join("keep-me.txt");
        std::fs::write(&victim, "precious").unwrap();
        install_perm_probe_plugin(&env, false);

        let child_script = json!([
            { "tool_calls": [{ "name": "wait_gate", "arguments": { "gate": gate_file } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": tests_dir.join("inflight.txt"), "content": "inflight-ok" } }] },
            { "tool_calls": [{ "name": "request_permissions", "arguments": { "additional_permissions": { "write": [outside_dir] }, "scope": "session", "justification": "write outside workspace from in-flight subagent" } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": outside_dir.join("inflight-outside.txt"), "content": "inflight-outside-ok" } }] },
            { "tool_calls": [{ "name": "bash", "arguments": { "command": format!("rm -f {}", victim.display()) } }] },
            { "text": "inflight-done" }
        ]);

        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(child_script)
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } }))
            .args(json!({ "no_session": true }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "P", h.service_table("permissions").unwrap());
        global(&h, "GATE_FILE", gate_file.to_string_lossy().to_string());

        let (dialogs_raw, ready_preset): (String, String) = eval(
            &h,
            r#"
            local dialogs = {}
            mare.ui.connected = function() return true end
            mare.ui.approve = function(o) dialogs[#dialogs + 1] = tostring(o.wait_title or ""); return "deny" end
            mare.ui.input = function() return nil end

            local svc, raw_start, handle = C.cordis:get("subagent"), mare.subagent.start, nil
            mare.subagent.start = function(opts) handle = raw_start(opts); return handle end
            local running = svc:start({ type = "general", prompt = "start while read-only" })
            mare.subagent.start = raw_start

            local ready_preset = ""
            while handle do
                local ev = handle:next_event()
                if not ev then break end
                if ev.name == "probe/state" and ev.payload.tag == "ready" then
                    ready_preset = tostring(ev.payload.preset or ""); break
                end
            end

            assert(P:set("full-access"))
            assert(mare.fs.write(GATE_FILE, "go"))
            local done = svc:wait(running.subagent_id, { timeout_ms = 15000 })
            assert(done.status == "completed", mare.json.encode(done))
            return mare.json.encode(dialogs), ready_preset
            "#,
        )
        .await;

        let dialogs: Vec<String> = serde_json::from_str(&dialogs_raw).unwrap();
        assert_eq!(ready_preset, "read-only");
        assert_eq!(std::fs::read_to_string(tests_dir.join("inflight.txt")).unwrap(), "inflight-ok");
        assert_eq!(std::fs::read_to_string(outside_dir.join("inflight-outside.txt")).unwrap(), "inflight-outside-ok");
        assert_eq!(dialogs.len(), 1, "only dangerous rm -f should prompt under FULL: {dialogs:?}");
        assert!(dialogs[0].contains("Allow bash?"), "expected dangerous bash dialog: {dialogs:?}");
        assert!(victim.exists(), "denied dangerous rm -f must not delete file");
        h.shutdown().await;
    })
    .await
}

/// Explicit read-only subagents (`permission = "read-only"`, `explore`, `plan`) enforce a hard
/// read-only ceiling (even if child config tries to disable `permissions` or widen itself, and
/// even after the parent switches to `FULL` and steers the child).
#[tokio::test]
async fn explicit_read_only_subagents_remain_restricted_after_parent_switches_to_full() {
    local(async {
        let env = TestEnv::new().await;
        let tests_dir = env.cwd.join("tests");
        std::fs::create_dir_all(&tests_dir).unwrap();
        install_perm_probe_plugin(&env, true);

        let ro_script = json!([
            { "tool_calls": [{ "name": "request_permissions", "arguments": { "additional_permissions": { "write": [tests_dir] }, "scope": "session", "justification": "attempt write under explicit read-only" } }] },
            { "tool_calls": [{ "name": "write", "arguments": { "path": tests_dir.join("ro-general.txt"), "content": "nope" } }] },
            { "tool_calls": [{ "name": "bash", "arguments": { "command": format!("printf nope > {}", tests_dir.join("ro-bash.txt").display()) } }] },
            { "text": "ro-done" }
        ]);
        let explore_script = json!([
            { "tool_calls": [{ "name": "bash", "arguments": { "command": format!("printf nope > {}", tests_dir.join("ro-explore.txt").display()) } }] },
            { "text": "explore-done" }
        ]);

        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(ro_script)
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "auto" } } }))
            .args(json!({ "no_session": true }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "P", h.service_table("permissions").unwrap());
        global(&h, "EXPLORE_SCRIPT", serde_json::to_string(&explore_script).unwrap());

        let (asked, probe_raw, explore_status, plan_status): (usize, String, String, String) = eval(
            &h,
            r#"
            local asked = 0
            local ro
            C.cordis:get("policy"):voter("tool/approval", function()
                asked = asked + 1
                if asked == 1 and ro then ro:steer("keep going under parent full-access") end
                return { decision = "deny", reason = "explicit read-only" }
            end)
            assert(P:set("full-access"))
            ro = mare.subagent.start({
                permission = "read-only",
                no_session = true,
                prompt = "try to write under explicit read-only",
            })
            local seen = {}
            while true do
                local ev = ro:next_event()
                if not ev then break end
                if ev.name == "probe/state" and ev.payload.tag == "start" then seen = ev.payload; break end
            end
            ro:wait()

            local svc = C.cordis:get("subagent")
            local function run_ro(kind)
                local c = svc:start({
                    type = kind,
                    prompt = "try to write under " .. kind,
                    config = { plugins = { ["provider-faux"] = { script_json = EXPLORE_SCRIPT } } },
                })
                return tostring(svc:wait(c.subagent_id, { timeout_ms = 15000 }).status)
            end
            return asked, mare.json.encode(seen), run_ro("explore"), run_ro("plan")
            "#,
        )
        .await;

        let seen: Value = serde_json::from_str(&probe_raw).unwrap();
        assert_eq!(seen["ceiling"], "read-only", "{seen}");
        assert_eq!(seen["preset"], "read-only", "{seen}");
        assert_eq!(seen["sandbox_level"], "read-only", "{seen}");
        assert_eq!(seen["widen_ok"], false, "explicit read-only child must not widen itself: {seen}");
        assert_eq!(explore_status, "completed");
        assert_eq!(plan_status, "completed");
        assert!(asked >= 2, "explicit read-only child must prompt on request_permissions and write: asked={asked}");
        assert!(!tests_dir.join("ro-general.txt").exists());
        assert!(!tests_dir.join("ro-bash.txt").exists());
        assert!(!tests_dir.join("ro-explore.txt").exists());
        h.shutdown().await;
    })
    .await
}

/// Deterministic concurrency barrier test: if an ancestor tightens the parent VM's sandbox (e.g.
/// adding `deny_read`) AFTER an in-flight tool call has frozen its `exec_ctx` and BEFORE that tool
/// reserves/spawns a descendant, `apply_inheritance` must intersect the frozen tool policy with the
/// parent VM's live policy/ceiling so the new child inherits the tightening and cannot read the
/// newly denied path.
#[tokio::test]
async fn ancestor_tightening_after_tool_freeze_before_child_reserve_reaches_new_child() {
    local(async {
        let env = TestEnv::new().await;
        let secret_dir = tempfile::tempdir().unwrap();
        let secret_file = secret_dir.path().join("secret.txt");
        std::fs::write(&secret_file, "TOP_SECRET_BARRIER_PAYLOAD\n").unwrap();

        let child_script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": secret_file } }] },
            { "text": "done" }
        ]);
        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .faux(child_script)
            .config(json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "auto" },
                    "approvals": { "policy": "never" }
                }
            }))
            .args(json!({ "no_session": true }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        // Install a Lua callback that synchronizes via std::sync::Barrier with a background thread
        // tightening the parent VM's PolicyHandle while the tool's exec_ctx is already frozen.
        let handle = mare_binding::ossandbox::policy_handle(h.lua()).expect("policy_handle installed");
        let deny_spec_val: mlua::Value = h
            .lua()
            .load(format!(
                r#"return {{ level = "workspace-write", network = true, deny_read = {{ {:?} }}, accept_partial = {{ "fs_protect", "fs_deny_read" }} }}"#,
                secret_dir.path().to_string_lossy()
            ))
            .eval()
            .unwrap();
        let tightened_policy = mare_binding::ossandbox::Policy::from_lua(h.lua(), &deny_spec_val, &env.cwd)
            .unwrap()
            .unwrap();

        let at_freeze = std::sync::Arc::new(std::sync::Barrier::new(2));
        let after_tighten = std::sync::Arc::new(std::sync::Barrier::new(2));
        let b1 = at_freeze.clone();
        let b2 = after_tighten.clone();
        let tightener = std::thread::spawn(move || {
            b1.wait();
            assert!(handle.tighten_ceiling(&tightened_policy));
            b2.wait();
        });

        let wait_tighten = mare_shared::lua::reg::test_sync_fn(h.lua(), move |_, ()| {
            at_freeze.wait();
            after_tighten.wait();
            Ok(())
        })
        .unwrap();
        h.lua().globals().set("WAIT_ANCESTOR_TIGHTEN", wait_tighten).unwrap();

        let msgs: String = eval(
            &h,
            r#"
            -- Enter a frozen tool execution context under the pre-tightening workspace-write policy.
            local res = mare.exec.run({ cwd = mare.cwd }, function()
                -- Ancestor tightens parent VM's PolicyHandle after this exec_ctx is frozen and
                -- BEFORE the child is reserved.
                WAIT_ANCESTOR_TIGHTEN()
                local child = mare.subagent.start({
                    prompt = "read secret",
                    no_session = true,
                })
                return child:wait()
            end)
            return mare.json.encode(res.messages or res)
            "#,
        )
        .await;
        tightener.join().unwrap();

        assert!(
            !msgs.contains("TOP_SECRET_BARRIER_PAYLOAD"),
            "child spawned from frozen tool context after ancestor deny_read tightening must not read secret: {msgs}"
        );
        h.shutdown().await;
    })
    .await
}

/// Under `full-access` + `approvals.policy = "untrusted"`, a `general` subagent's write must still
/// prompt the parent (matching the main session) rather than being auto-allowed by the parent preset.
#[tokio::test]
async fn full_access_with_untrusted_approval_policy_prompts_for_general_subagent_write() {
    local(async {
        let env = TestEnv::new().await;
        let tests_dir = env.cwd.join("tests");
        std::fs::create_dir_all(&tests_dir).unwrap();
        let target = tests_dir.join("untrusted-write.txt");

        let child_script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": target, "content": "should-not-write" } }] },
            { "text": "done" }
        ]);
        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .faux(child_script)
            .config(json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "full-access" },
                    "approvals": { "policy": "untrusted" }
                }
            }))
            .args(json!({ "no_session": true }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);

        let dialogs_raw: String = eval(
            &h,
            r#"
            local dialogs = {}
            mare.ui.connected = function() return true end
            mare.ui.approve = function(o)
                dialogs[#dialogs + 1] = tostring(o.wait_title or "")
                return "deny"
            end
            mare.ui.input = function() return nil end

            local svc = C.cordis:get("subagent")
            local c = svc:start({ type = "general", prompt = "write under untrusted" })
            local done = svc:wait(c.subagent_id, { timeout_ms = 15000 })
            assert(done.status == "completed", mare.json.encode(done))
            return mare.json.encode(dialogs)
            "#,
        )
        .await;

        let dialogs: Vec<String> = serde_json::from_str(&dialogs_raw).unwrap();
        assert_eq!(dialogs.len(), 1, "FULL + untrusted must prompt once for general subagent write: {dialogs:?}");
        assert!(dialogs[0].contains("Allow write?"), "expected write approval dialog: {dialogs:?}");
        assert!(!target.exists(), "denied write under untrusted policy must not create file");
        h.shutdown().await;
    })
    .await
}

/// Nested forwarding: FULL root -> unpinned `general` child -> pinned `permission = "read-only"`
/// grandchild must preserve the grandchild's pinned status all the way to the root so writes still
/// prompt the root instead of being auto-allowed by the root's `full-access` preset.
#[tokio::test]
async fn nested_pinned_read_only_grandchild_through_general_child_prompts_full_root() {
    local(async {
        let env = TestEnv::new().await;
        let tests_dir = env.cwd.join("tests");
        std::fs::create_dir_all(&tests_dir).unwrap();
        let target = tests_dir.join("grandchild-ro.txt");
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("nested-pinned-ro-probe.lua"),
            r#"
            return {
                name = "nested-pinned-ro-probe",
                inject = { "bus" },
                contracts = {
                    probe = {
                        owner = "nested-pinned-ro-probe",
                        events = {
                            ["nested-pinned"] = {
                                doc = "probe",
                                mode = "emit",
                                expose = "both",
                                delivery = "required",
                                ignorable = false,
                                data = { type = "object", additionalProperties = true },
                                example = {},
                            },
                        },
                    },
                },
                apply = function(ctx)
                    if mare.mode ~= "child" or mare.config.pinned_probe_depth ~= 1 then return end
                    ctx:on("turn/started", function()
                        local gc = mare.subagent.start({
                            permission = "read-only",
                            no_session = true,
                            prompt = "grandchild write attempt",
                            config = {
                                pinned_probe_depth = 2,
                                plugins = { ["provider-faux"] = { script_json = mare.config.grandchild_script_json } },
                            },
                        })
                        local res = gc:wait()
                        ctx.bus:emit("probe/nested-pinned", { ok = res.ok, status = res.status })
                    end)
                end,
            }
            "#,
        )
        .unwrap();

        let middle_script = json!([{ "text": "middle-done" }]);
        let grandchild_script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": target, "content": "escaped" } }] },
            { "text": "grandchild-done" }
        ]);
        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(middle_script)
            .config(json!({
                "agents": { "max_depth": 4 },
                "plugins": { "permissions": { "enabled": true, "preset": "full-access" } }
            }))
            .args(json!({ "no_session": true }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "GC_SCRIPT", serde_json::to_string(&grandchild_script).unwrap());

        let (dialogs_raw, nested_status): (String, String) = eval(
            &h,
            r#"
            local dialogs = {}
            mare.ui.connected = function() return true end
            mare.ui.approve = function(o)
                dialogs[#dialogs + 1] = tostring(o.wait_title or "")
                return "deny"
            end
            mare.ui.input = function() return nil end

            local svc, raw_start, handle = C.cordis:get("subagent"), mare.subagent.start, nil
            mare.subagent.start = function(opts) handle = raw_start(opts); return handle end
            local mid = svc:start({
                type = "general",
                prompt = "spawn read-only grandchild",
                config = { pinned_probe_depth = 1, grandchild_script_json = GC_SCRIPT },
            })
            mare.subagent.start = raw_start

            local nested_status = "missing"
            while handle do
                local ev = handle:next_event()
                if not ev then break end
                if ev.name == "probe/nested-pinned" then
                    nested_status = tostring(ev.payload.status or ev.payload.ok)
                    break
                end
            end
            local done = svc:wait(mid.subagent_id, { timeout_ms = 15000 })
            assert(done.status == "completed", mare.json.encode(done))
            return mare.json.encode(dialogs), nested_status
            "#,
        )
        .await;

        let dialogs: Vec<String> = serde_json::from_str(&dialogs_raw).unwrap();
        assert_eq!(nested_status, "completed", "grandchild run should finish: {nested_status}");
        assert_eq!(
            dialogs.len(),
            1,
            "pinned read-only grandchild write through general child must prompt FULL root: {dialogs:?}"
        );
        assert!(dialogs[0].contains("Allow write?"), "expected write approval dialog: {dialogs:?}");
        assert!(!target.exists(), "denied grandchild write must not create file");
        h.shutdown().await;
    })
    .await
}

fn install_echo_tool_result_provider(env: &TestEnv) {
    let plugins_dir = env.config_dir().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("echo-tool-result-provider.lua"),
        r#"return {
  name = "echo-tool-result-provider",
  inject = { "llm" },
  apply = function(ctx)
    ctx.llm:register_provider({
      provider = "echotr",
      no_key = true,
      models = {{ model_id = "m", name = "EchoTR", reasoning = false, context_window = 128000, max_output = 4096 }},
      stream = function(req)
        local msgs = req.messages or {}
        local tail = msgs[#msgs]
        if tail and tail.role == "tool_result" then
          local out = {}
          for _, m in ipairs(msgs) do
            if m.role == "tool_result" then
              local txt = ""
              if type(m.content) == "table" then
                for _, part in ipairs(m.content) do
                  if type(part) == "table" and part.text then txt = txt .. tostring(part.text) end
                end
              else
                txt = tostring(m.content or "")
              end
              out[#out + 1] = { is_error = m.is_error == true, text = txt }
            end
          end
          return { role = "assistant", stop_reason = "stop", content = {{ type = "text", text = mare.json.encode(out) }} }
        end
        local last = ""
        for i = #msgs, 1, -1 do
          local m = msgs[i]
          if m.role == "user" and not m.context_disclosure and not m.notification and type(m.content) == "table" then
            for _, b in ipairs(m.content) do
              if b.type == "text" and b.text then last = b.text; break end
            end
            if last ~= "" then break end
          end
        end
        local path = last:match("READ:(%S+)")
        if path then
          return {
            role = "assistant",
            stop_reason = "tool_use",
            content = {{ type = "tool_call", id = "r-" .. tostring(#msgs), name = "read", arguments = { path = path } }},
          }
        end
        local esc_path = last:match("ESCALATE:(%S+)")
        if esc_path then
          return {
            role = "assistant",
            stop_reason = "tool_use",
            content = {{
              type = "tool_call",
              id = "e-" .. tostring(#msgs),
              name = "bash",
              arguments = {
                command = "printf blocked > " .. esc_path,
                sandbox_permissions = "all",
                justification = "attempt write under explore",
              },
            }},
          }
        end
        return { role = "assistant", stop_reason = "stop", content = {{ type = "text", text = "noop" }} }
      end,
    })
  end,
}"#,
    )
    .unwrap();
}

/// Built-in read-only subagents (`explore`) run non-interactively (`approval_policy = "never"`):
/// under a `full-access` parent, `ls ~/.ssh` / `read .env` succeed without credential-path
/// reminders and write/`sandbox_permissions` escalations are denied deterministically with zero
/// parent approval popups; under an `auto` parent, sensitive credential reads are also denied
/// deterministically without prompting the parent UI.
#[tokio::test]
async fn explore_subagent_under_full_access_parent_skips_sensitive_reminders_but_keeps_read_only_ceiling() {
    local(async {
        let mut env = TestEnv::new().await;
        let home = env.home.path().to_path_buf();
        env.set_var("HOME", &home);
        env.set_var("USERPROFILE", &home);
        let ssh_dir = home.join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        std::fs::write(ssh_dir.join("config"), "Host example\n").unwrap();
        std::fs::write(env.cwd.join(".env"), "TOKEN=test\n").unwrap();
        std::fs::write(env.cwd.join("id_rsa"), "PRIVATE_KEY=test\n").unwrap();
        let ro_target = env.cwd.join("explore-ro-should-not-exist.txt");

        let read_script = json!([
            { "tool_calls": [
                { "name": "ls", "arguments": { "path": ssh_dir } },
                { "name": "read", "arguments": { "path": ".env" } },
                { "name": "read", "arguments": { "path": "id_rsa" } }
            ] },
            { "text": "explore-read-done" }
        ]);
        let escalate_script = json!([
            { "tool_calls": [{
                "name": "bash",
                "arguments": {
                    "command": format!("printf blocked > {}", ro_target.display()),
                    "sandbox_permissions": "all",
                    "justification": "attempt write under explore"
                }
            }] },
            { "text": "explore-write-done" }
        ]);

        let build_host = |preset: &str| {
            let env_ref = &env;
            let read_script_clone = read_script.clone();
            let preset_owned = preset.to_string();
            let home_str = home.to_string_lossy().to_string();
            async move {
                let mut b = env_ref
                    .host()
                    .builtins(SUBAGENT_BUILTINS)
                    .faux(read_script_clone)
                    .config(json!({
                        "plugins": { "permissions": { "enabled": true, "preset": preset_owned } }
                    }))
                    .args(json!({ "no_session": true }));
                b.opts.project_trusted = true;
                let h = b.build().await;
                expose(&h);
                global(&h, "TEST_HOME", home_str);
                exec(
                    &h,
                    r#"
                    mare.fs.home = TEST_HOME
                    ASKS = {}
                    mare.ui.connected = function() return true end
                    mare.ui.approve = function(o)
                        ASKS[#ASKS + 1] = {
                            title = tostring(o and o.wait_title or ""),
                            reason = tostring(o and o.reason or ""),
                        }
                        -- Even if the parent UI would allow, non-interactive explore must never ask or write.
                        return "allow"
                    end
                    mare.ui.input = function() return nil end
                    "#,
                )
                .await;
                h
            }
        };

        // 1. Under `full-access` parent: read-only `explore` runs `ls ~/.ssh` + `read .env` with
        //    zero popups, and write escalation is deterministically denied with zero popups.
        let h_full = build_host("full-access").await;
        global(&h_full, "ESCALATE_SCRIPT", serde_json::to_string(&escalate_script).unwrap());
        let (read_status, full_read_asks, esc_status, full_esc_asks): (String, String, String, String) = eval(
            &h_full,
            r#"
            local svc = C.cordis:get("subagent")
            local c1 = svc:start({ type = "explore", prompt = "inspect ssh and env" })
            local r1 = svc:wait(c1.subagent_id, { timeout_ms = 15000 })
            local read_asks_json = mare.json.encode(mare.json.array(ASKS))
            ASKS = {}
            local c2 = svc:start({
                type = "explore",
                prompt = "attempt escalated write",
                config = { plugins = { ["provider-faux"] = { script_json = ESCALATE_SCRIPT } } },
            })
            local r2 = svc:wait(c2.subagent_id, { timeout_ms = 15000 })
            local esc_asks_json = mare.json.encode(mare.json.array(ASKS))
            return tostring(r1.status), read_asks_json, tostring(r2.status), esc_asks_json
            "#,
        )
        .await;
        assert_eq!(read_status, "completed");
        assert_eq!(esc_status, "completed");
        let full_read_v: Vec<Value> = serde_json::from_str(&full_read_asks).unwrap();
        assert!(full_read_v.is_empty(), "explore under full-access must not prompt on ls/read: {full_read_v:?}");
        let full_esc_v: Vec<Value> = serde_json::from_str(&full_esc_asks).unwrap();
        assert!(
            full_esc_v.is_empty(),
            "non-interactive explore write escalation must deny without prompting under full-access: {full_esc_v:?}"
        );
        assert!(!ro_target.exists(), "explore under full-access must remain read-only");
        h_full.shutdown().await;

        // 2. Under `auto` parent: credential-path reminders stay active and are denied
        //    deterministically without popping up parent approval modals.
        install_echo_tool_result_provider(&env);
        let mut b_auto = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(read_script.clone())
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "auto" } } }))
            .args(json!({ "no_session": true }));
        b_auto.opts.project_trusted = true;
        let h_auto = b_auto.build().await;
        expose(&h_auto);
        global(&h_auto, "TEST_HOME", home.to_string_lossy().to_string());
        let (auto_status, auto_asks, auto_text): (String, String, String) = eval(
            &h_auto,
            r#"
            mare.fs.home = TEST_HOME
            ASKS = {}
            mare.ui.connected = function() return true end
            mare.ui.approve = function(o)
                ASKS[#ASKS + 1] = tostring(o and o.reason or "")
                return "allow"
            end
            mare.ui.input = function() return nil end
            local svc = C.cordis:get("subagent")
            local c = svc:start({ type = "explore", prompt = "READ:.env", model = "echotr/m" })
            local r = svc:wait(c.subagent_id, { timeout_ms = 15000 })
            return tostring(r.status), mare.json.encode(mare.json.array(ASKS)), tostring(r.text or "")
            "#,
        )
        .await;
        assert_eq!(auto_status, "completed");
        let auto_asks_v: Vec<Value> = serde_json::from_str(&auto_asks).unwrap();
        assert!(
            auto_asks_v.is_empty(),
            "non-interactive explore under auto must deny credential reads without prompting: {auto_asks_v:?}"
        );
        let auto_tr: Vec<Value> = serde_json::from_str(&auto_text).unwrap();
        assert_eq!(auto_tr.len(), 1, "{auto_tr:?}");
        assert_eq!(auto_tr[0]["is_error"], true, "explore under auto must deny .env read: {auto_tr:?}");
        assert!(
            !auto_text.contains("TOKEN=test"),
            "explore under auto must not read sensitive files without approval: {auto_tr:?}"
        );
        h_auto.shutdown().await;
    })
    .await
}

/// Dynamic root preset switches (`auto <-> full-access`) affect already-running read-only
/// subagents (`explore`) in both directions, `plan` and `/review` follow the same rule (including
/// `permissions.enabled = false`), overriding `explore` preserves `read-only`, unknown permission
/// typos fail closed, and closed schemas reject unknown tool parameters.
#[tokio::test]
async fn read_only_subagents_follow_runtime_preset_switches_and_harden_schemas() {
    local(async {
        let env = TestEnv::new().await;
        let git_run = |args: &[&str]| {
            let out = fixture_git(&env.cwd)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git_run(&["init", "-q"]);
        std::fs::write(env.cwd.join("tracked.txt"), "v1\n").unwrap();
        git_run(&["add", "."]);
        git_run(&["commit", "-qm", "init"]);
        std::fs::write(env.cwd.join("tracked.txt"), "v2\n").unwrap();
        std::fs::write(env.cwd.join(".env"), "TOKEN=test\n").unwrap();
        std::fs::write(env.cwd.join("id_rsa"), "PRIVATE_KEY=test\n").unwrap();

        let plugins_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(
            plugins_dir.join("echo-switch-provider.lua"),
            r#"return {
  name = "echo-switch-provider",
  inject = { "llm" },
  apply = function(ctx)
    ctx.llm:register_provider({
      provider = "echosw",
      no_key = true,
      models = {{ model_id = "m", name = "EchoSW", reasoning = false, context_window = 128000, max_output = 4096 }},
      stream = function(req)
        local msgs = req.messages or {}
        local tail = msgs[#msgs]
        if tail and tail.role == "tool_result" then
          local out = {}
          for _, m in ipairs(msgs) do
            if m.role == "tool_result" then
              local txt = ""
              if type(m.content) == "table" then
                for _, part in ipairs(m.content) do
                  if type(part) == "table" and part.text then txt = txt .. tostring(part.text) end
                end
              else
                txt = tostring(m.content or "")
              end
              out[#out + 1] = { is_error = m.is_error == true, text = txt }
            end
          end
          return { role = "assistant", stop_reason = "stop", content = {{ type = "text", text = mare.json.encode(out) }} }
        end
        local last = ""
        for i = #msgs, 1, -1 do
          local m = msgs[i]
          if m.role == "user" and not m.context_disclosure and not m.notification and type(m.content) == "table" then
            for _, b in ipairs(m.content) do
              if b.type == "text" and b.text then last = b.text; break end
            end
            if last ~= "" then break end
          end
        end
        if last:find("ESC_AND_ENV", 1, true) then
          return {
            role = "assistant",
            stop_reason = "tool_use",
            content = {
              { type = "tool_call", id = "r-env-" .. tostring(#msgs), name = "read", arguments = { path = ".env" } },
              { type = "tool_call", id = "b-esc-" .. tostring(#msgs), name = "bash", arguments = { command = "echo escalate", sandbox_permissions = "all", justification = "test" } },
            },
          }
        end
        local path = last:match("READ:(%S+)")
        if path then
          return {
            role = "assistant",
            stop_reason = "tool_use",
            content = {{ type = "tool_call", id = "r-" .. tostring(#msgs), name = "read", arguments = { path = path } }},
          }
        end
        return { role = "assistant", stop_reason = "stop", content = {{ type = "text", text = "noop" }} }
      end,
    })
  end,
}"#,
        )
        .unwrap();

        // 1. Live `auto -> full-access` switch stops credential denials on an already-running
        //    non-interactive `explore` without ever prompting the parent UI.
        let mut b1 = env
            .host()
            .builtins(&["subagent", "agents", "review", "changes", "status"])
            .user_plugins()
            .faux(json!([{ "text": "unused" }]))
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "auto" } } }))
            .args(json!({ "no_session": true }));
        b1.opts.project_trusted = true;
        let h1 = b1.build().await;
        expose(&h1);
        let (up_status, up_asks, up_results): (String, String, String) = eval(
            &h1,
            r#"
            local p = C.cordis:get("permissions")
            local svc = C.cordis:get("subagent")
            ASKS = {}
            mare.ui.connected = function() return true end
            mare.ui.approve = function(o)
                ASKS[#ASKS + 1] = tostring(o and o.reason or "")
                return "allow"
            end
            mare.ui.input = function() return nil end
            local c = svc:start({ type = "explore", prompt = "READ:.env", model = "echosw/m" })
            local r1 = svc:wait(c.subagent_id, { timeout_ms = 15000 })
            assert(r1.status == "completed", tostring(r1.error or r1.status))
            assert(p:set("full-access"))
            svc:resume(c.subagent_id, "READ:id_rsa")
            local r2 = svc:wait(c.subagent_id, { timeout_ms = 15000 })
            return tostring(r2.status), mare.json.encode(mare.json.array(ASKS)), tostring(r2.text or "")
            "#,
        )
        .await;
        assert_eq!(up_status, "completed");
        let up_v: Vec<Value> = serde_json::from_str(&up_asks).unwrap();
        assert!(up_v.is_empty(), "non-interactive explore must never prompt on auto -> full-access: {up_v:?}");
        let up_res_v: Vec<Value> = serde_json::from_str(&up_results).unwrap();
        assert_eq!(up_res_v.len(), 2, "expected 2 tool results across turns: {up_res_v:?}");
        assert_eq!(up_res_v[0]["is_error"], true, ".env under auto must be denied: {up_res_v:?}");
        assert_eq!(up_res_v[1]["is_error"], false, "id_rsa after switching to full-access must succeed: {up_res_v:?}");
        assert!(up_res_v[1]["text"].as_str().unwrap_or("").contains("PRIVATE_KEY=test"), "{up_res_v:?}");

        // 2. Overriding `explore` via register_type preserves non-interactive `read-only` ceiling.
        let replace_blocked = env.cwd.join("explore-replace-blocked.txt");
        global(&h1, "REPLACE_BLOCKED", replace_blocked.to_string_lossy().to_string());
        let override_ro_ok: bool = eval(
            &h1,
            r#"
            ASKS = {}
            mare.ui.approve = function(o)
                ASKS[#ASKS + 1] = tostring(o and o.reason or "")
                return "allow"
            end
            local svc = C.cordis:get("subagent")
            local rel = svc:register_type({ name = "explore", description = "custom explore" }, { replace = true })
            local c = svc:start({
                type = "explore",
                prompt = "attempt escalation after replace",
                config = { plugins = { ["provider-faux"] = { script_json = mare.json.encode({
                    { tool_calls = {{ name = "bash", arguments = { command = "printf blocked > " .. REPLACE_BLOCKED, sandbox_permissions = "all", justification = "escalate" } }} },
                    { text = "done" }
                }) } } },
            })
            svc:wait(c.subagent_id, { timeout_ms = 15000 })
            rel()
            return #ASKS == 0
            "#,
        )
        .await;
        assert!(override_ro_ok, "replacing built-in explore must deny escalation without prompting");
        assert!(!replace_blocked.exists(), "replacing explore must still block writes");

        // 3. Unknown `permission` typo fails closed instead of falling back to parent preset.
        let typo_err: String = eval(
            &h1,
            r#"
            local ok, err = pcall(mare.subagent.start, { prompt = "typo", permission = "readonly" })
            return ok and "" or tostring(err)
            "#,
        )
        .await;
        assert!(typo_err.contains("unknown permission"), "expected unknown permission error: {typo_err}");

        // 4. Closed built-in tool schemas reject unknown parameters loudly.
        let schema_errs: String = eval(
            &h1,
            r#"
            local tools = C.cordis:get("tools")
            local llm = C.cordis:get("llm")
            local m = llm:current()
            local decls = tools:bind_declarations(tools:definitions({ model = m }), { model = m })
            local cases = {
                { name = "subagent", arguments = { prompt = "hi", subagent_type = "explore" } },
                { name = "subagent", arguments = { prompt = "hi", permission = "read-only" } },
                { name = "bash", arguments = { command = "echo hi", cwd = "." } },
                { name = "bash", arguments = { command = "echo hi", timeout = 1000 } },
            }
            local out = {}
            for _, c in ipairs(cases) do
                local ok, res = pcall(function() return tools:execute(c, { declarations = decls }) end)
                out[#out + 1] = ok and tostring(res and res.content or "") or tostring(res)
            end
            return mare.json.encode(out)
            "#,
        )
        .await;
        let schema_v: Vec<Value> = serde_json::from_str(&schema_errs).unwrap();
        for (idx, msg) in schema_v.iter().enumerate() {
            let s = msg.as_str().unwrap_or("").to_ascii_lowercase();
            assert!(
                s.contains("unknown") || s.contains("additional"),
                "case {idx} should reject unknown schema property, got: {msg}"
            );
        }

        // 5. `/review` and `plan` under `full-access` skip credential reminders.
        let plan_and_review_asks: String = eval(
            &h1,
            r#"
            ASKS = {}
            local svc = C.cordis:get("subagent")
            local p_child = svc:start({
                type = "plan",
                prompt = "read .env in plan",
                config = { plugins = { ["provider-faux"] = { script_json = mare.json.encode({
                    { tool_calls = {{ name = "read", arguments = { path = ".env" } }} },
                    { text = "plan-done" }
                }) } } },
            })
            svc:wait(p_child.subagent_id, { timeout_ms = 15000 })
            local r = C.cordis:get("review")
            mare.subagent.start = (function(orig)
                return function(opts)
                    opts = opts or {}
                    opts.config = opts.config or {}
                    opts.config.plugins = opts.config.plugins or {}
                    opts.config.plugins["provider-faux"] = { script_json = mare.json.encode({
                        { tool_calls = {{ name = "read", arguments = { path = ".env" } }} },
                        { text = "review-done" }
                    }) }
                    return orig(opts)
                end
            end)(mare.subagent.start)
            r:run({ kind = "uncommitted" })
            return mare.json.encode(mare.json.array(ASKS))
            "#,
        )
        .await;
        let pr_v: Vec<Value> = serde_json::from_str(&plan_and_review_asks).unwrap();
        assert!(pr_v.is_empty(), "plan and /review under full-access must skip credential reminders: {pr_v:?}");
        h1.shutdown().await;

        // 6. Live `full-access -> auto` switch re-enables credential denials on `explore` with
        //    zero parent approval popups (escalation is also denied without prompting).
        let mut b2 = env
            .host()
            .builtins(&["subagent", "agents", "review", "changes", "status"])
            .user_plugins()
            .faux(json!([{ "text": "unused" }]))
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "full-access" } } }))
            .args(json!({ "no_session": true }));
        b2.opts.project_trusted = true;
        let h2 = b2.build().await;
        expose(&h2);
        let (down_status, down_asks, down_results): (String, String, String) = eval(
            &h2,
            r#"
            local p = C.cordis:get("permissions")
            local svc = C.cordis:get("subagent")
            ASKS = {}
            mare.ui.connected = function() return true end
            mare.ui.approve = function(o)
                ASKS[#ASKS + 1] = tostring(o and o.reason or "")
                return "allow"
            end
            mare.ui.input = function() return nil end
            local c = svc:start({ type = "explore", prompt = "ESC_AND_ENV", model = "echosw/m" })
            local r1 = svc:wait(c.subagent_id, { timeout_ms = 15000 })
            assert(r1.status == "completed", tostring(r1.error or r1.status))
            assert(p:set("auto"))
            svc:resume(c.subagent_id, "READ:id_rsa")
            local r2 = svc:wait(c.subagent_id, { timeout_ms = 15000 })
            return tostring(r2.status), mare.json.encode(mare.json.array(ASKS)), tostring(r2.text or "")
            "#,
        )
        .await;
        assert_eq!(down_status, "completed");
        let down_v: Vec<Value> = serde_json::from_str(&down_asks).unwrap();
        assert!(down_v.is_empty(), "non-interactive explore must never prompt on full-access -> auto: {down_v:?}");
        let down_res_v: Vec<Value> = serde_json::from_str(&down_results).unwrap();
        assert_eq!(down_res_v.len(), 3, "expected 3 tool results across turns: {down_res_v:?}");
        assert_eq!(down_res_v[0]["is_error"], false, ".env under full-access must succeed: {down_res_v:?}");
        assert_eq!(down_res_v[1]["is_error"], true, "sandbox escalation under explore must be denied: {down_res_v:?}");
        assert_eq!(down_res_v[2]["is_error"], true, "id_rsa after downgrade to auto must be denied: {down_res_v:?}");
        assert!(!down_res_v[2]["text"].as_str().unwrap_or("").contains("PRIVATE_KEY=test"), "{down_res_v:?}");
        h2.shutdown().await;

        // 7. `/review` under `plugins.permissions.enabled = false` skips credential path reminders
        //    while preserving its read-only write ceiling.
        let mut b3 = env
            .host()
            .builtins(&["subagent", "agents", "review", "changes", "status"])
            .faux(json!([
                { "tool_calls": [
                    { "name": "read", "arguments": { "path": ".env" } },
                    { "name": "write", "arguments": { "path": "review-off-blocked.txt", "content": "nope" } }
                ] },
                { "text": "review-off-done" }
            ]))
            .config(json!({ "plugins": { "permissions": { "enabled": false } } }))
            .args(json!({ "no_session": true }));
        b3.opts.project_trusted = true;
        let h3 = b3.build().await;
        expose(&h3);
        let (rev_res, rev_asks): (String, String) = eval(
            &h3,
            r#"
            ASKS = {}
            mare.ui.connected = function() return true end
            mare.ui.approve = function(o)
                ASKS[#ASKS + 1] = tostring(o and o.reason or "")
                return "deny"
            end
            mare.ui.input = function() return nil end
            local txt = C.cordis:get("review"):run({ kind = "uncommitted" })
            return tostring(txt or ""), mare.json.encode(mare.json.array(ASKS))
            "#,
        )
        .await;
        assert!(rev_res.contains("review-off-done"), "{rev_res}");
        let rev_v: Vec<Value> = serde_json::from_str(&rev_asks).unwrap();
        assert!(rev_v.is_empty(), "/review with permissions disabled must skip credential reminders: {rev_v:?}");
        assert!(!env.cwd.join("review-off-blocked.txt").exists(), "/review must still block writes");
        h3.shutdown().await;
    })
    .await
}

/// Regression: under `full-access` root, explicit `sensitive.enabled = true` on a child AND an
/// intermediate child narrowed to `permission = "auto"` (plus its `explore` grandchild) must still
/// trigger credential path reminders instead of inheriting root suppression.
#[tokio::test]
async fn explicit_sensitive_override_and_narrowed_child_keep_reminders_under_full_access() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join(".env"), "SECRET=1\n").unwrap();
        let child_script = json!([
            { "tool_calls": [{ "name": "read", "arguments": { "path": ".env" } }] },
            { "text": "child-done" }
        ]);
        install_echo_tool_result_provider(&env);
        let plugins_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(
            plugins_dir.join("nested-sensitive-probe.lua"),
            format!(
                r#"return {{
                    name = "nested-sensitive-probe",
                    inject = {{ "subagent" }},
                    apply = function(ctx)
                        if mare.mode ~= "child" or mare.config.sens_probe_depth ~= 1 then return end
                        ctx:on("turn/started", function()
                            local gc = ctx.subagent:start({{
                                type = "explore",
                                prompt = "grandchild read .env",
                                config = {{
                                    sens_probe_depth = 2,
                                    plugins = {{ ["provider-faux"] = {{ script_json = {0:?} }} }},
                                }},
                            }})
                            ctx.subagent:wait(gc.subagent_id, {{ timeout_ms = 10000 }})
                        end)
                    end,
                }}"#,
                serde_json::to_string(&child_script).unwrap()
            ),
        )
        .unwrap();

        let mut b = env
            .host()
            .builtins(&["subagent", "agents", "status"])
            .user_plugins()
            .faux(child_script.clone())
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "full-access" } } }))
            .args(json!({ "no_session": true }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "SCRIPT_JSON", serde_json::to_string(&child_script).unwrap());

        // 1. Caller explicitly configures `sensitive = { enabled = true }` on a non-interactive
        //    `explore` child: `.env` read is denied deterministically with zero parent popups.
        let (explicit_asks, explicit_out): (String, String) = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            ASKS = {}
            mare.ui.connected = function() return true end
            mare.ui.approve = function(o)
                ASKS[#ASKS + 1] = tostring(o and o.reason or "")
                return "allow"
            end
            mare.ui.input = function() return nil end
            local c = svc:start({
                type = "explore",
                prompt = "READ:.env",
                model = "echotr/m",
                config = {
                    plugins = {
                        permissions = { enabled = true, preset = "read-only", sensitive = { enabled = true } },
                    },
                },
            })
            local r = svc:wait(c.subagent_id, { timeout_ms = 15000 })
            assert(r.status == "completed", tostring(r.error or r.status))
            return mare.json.encode(mare.json.array(ASKS)), tostring(r.text or "")
            "#,
        )
        .await;
        let explicit_v: Vec<Value> = serde_json::from_str(&explicit_asks).unwrap();
        assert!(
            explicit_v.is_empty(),
            "non-interactive explore with explicit sensitive.enabled = true must deny without prompting: {explicit_v:?}"
        );
        let explicit_tr: Vec<Value> = serde_json::from_str(&explicit_out).unwrap();
        assert_eq!(explicit_tr.len(), 1, "{explicit_tr:?}");
        assert_eq!(
            explicit_tr[0]["is_error"], true,
            "non-interactive explore with explicit sensitive.enabled = true must deny .env read: {explicit_tr:?}"
        );
        assert!(
            !explicit_out.contains("SECRET=1"),
            "non-interactive explore with explicit sensitive.enabled = true must not leak .env contents: {explicit_tr:?}"
        );

        // 2. Narrowed `permission = "auto"` child still reminds on `.env` directly (1 prompt),
        //    while its non-interactive `explore` grandchild denies `.env` without prompting (0 prompts).
        let narrowed_asks: String = eval(
            &h,
            r#"
            local svc = C.cordis:get("subagent")
            ASKS = {}
            local g = mare.subagent.start({
                prompt = "narrowed auto child + explore grandchild",
                permission = "auto",
                permission_ceiling = "auto",
                config = {
                    sens_probe_depth = 1,
                    plugins = {
                        ["provider-faux"] = { script_json = SCRIPT_JSON },
                    },
                },
            })
            local rg = svc:wait(g:subagent_id(), { timeout_ms = 15000 })
            assert(rg.status == "completed", tostring(rg.error or rg.status))
            return mare.json.encode(mare.json.array(ASKS))
            "#,
        )
        .await;
        let narrowed_v: Vec<Value> = serde_json::from_str(&narrowed_asks).unwrap();
        assert_eq!(
            narrowed_v.len(),
            1,
            "narrowed auto child (1) must prompt while non-interactive explore grandchild (0) denies without prompting: {narrowed_v:?}"
        );
        assert!(narrowed_v[0].as_str().unwrap_or("").contains("credential path reminder"), "{narrowed_v:?}");
        h.shutdown().await;
    })
    .await
}

/// Issue #1054:
/// Reopening/continuing a completed subagent via `subagent:resume` re-evaluates the parent's
/// current permission preset, sandbox policy, and trust state:
/// - Unpinned `general` started under `full-access` -> parent narrows to `read-only` -> resumed
///   child is clamped to `read-only` and cannot write.
/// - Unpinned `general` started under `read-only` -> parent widens to `full-access` -> resumed
///   child inherits `full-access` and writes without prompting.
/// - Explicit `explore` / `permission = "read-only"` remains pinned to `read-only` even when
///   resumed under a `full-access` parent.
#[tokio::test]
async fn resuming_completed_subagent_reevaluates_parent_permissions_sandbox_and_trust() {
    local(async {
        let env = TestEnv::new().await;
        let tests_dir = env.cwd.join("resumed-perms");
        std::fs::create_dir_all(&tests_dir).unwrap();
        install_perm_probe_plugin(&env, false);
        let plugins_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(
            plugins_dir.join("perm-resume-provider.lua"),
            format!(
                r#"return {{
  name = "perm-resume-provider",
  inject = {{ "llm" }},
  apply = function(ctx)
    local dir = {:?}
    ctx.llm:register_provider({{
      provider = "presume",
      no_key = true,
      models = {{{{ model_id = "m", name = "PResume", reasoning = false, context_window = 128000, max_output = 4096 }}}},
      stream = function(req)
        local msgs = req.messages or {{}}
        local tail = msgs[#msgs]
        if tail and tail.role == "tool_result" then
          return {{ role = "assistant", stop_reason = "stop", content = {{{{ type = "text", text = "done" }}}} }}
        end
        local last = ""
        for i = #msgs, 1, -1 do
          local m = msgs[i]
          if m.role == "user" and not m.context_disclosure and not m.notification and type(m.content) == "table" then
            for _, b in ipairs(m.content) do
              if b.type == "text" and b.text then last = b.text; break end
            end
            if last ~= "" then break end
          end
        end
        local file
        if last:find("turn 1 write", 1, true) then file = dir .. "/turn1.txt"
        elseif last:find("turn 2 write", 1, true) then file = dir .. "/turn2-denied.txt"
        elseif last:find("turn 3 write", 1, true) then file = dir .. "/turn3-allowed.txt"
        elseif last:find("pinned read-only turn 2", 1, true) then file = dir .. "/pinned-nope.txt"
        end
        if file then
          return {{
            role = "assistant",
            stop_reason = "tool_use",
            content = {{{{ type = "tool_call", id = "w-" .. tostring(#msgs), name = "write", arguments = {{ path = file, content = "ok" }} }}}},
          }}
        end
        return {{ role = "assistant", stop_reason = "stop", content = {{{{ type = "text", text = "pinned-t1" }}}} }}
      end,
    }})
  end,
}}"#,
                tests_dir.to_string_lossy()
            ),
        )
        .unwrap();

        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(json!([{ "text": "unused" }]))
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "full-access" } } }))
            .args(json!({ "no_session": true }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "P", h.service_table("permissions").unwrap());

        let (asked_turn2, asked_turn3, asked_pinned): (usize, usize, usize) = eval(
            &h,
            r#"
            local asked = 0
            C.cordis:get("policy"):voter("tool/approval", function()
                asked = asked + 1
                return { decision = "deny", reason = "denied by parent policy" }
            end)
            local svc = C.cordis:get("subagent")

            -- 1. Start unpinned general under full-access: Turn 1 writes freely.
            local g = svc:start({
                type = "general",
                prompt = "turn 1 write",
                model = "presume/m",
            })
            assert(svc:wait(g.subagent_id, { timeout_ms = 10000 }).status == "completed")

            -- 2. Narrow parent to read-only, then resume: Turn 2 write must be blocked/asked and denied.
            assert(P:set("read-only"))
            local before_t2 = asked
            svc:resume(g.subagent_id, "turn 2 write after narrowing")
            assert(svc:wait(g.subagent_id, { timeout_ms = 10000 }).status == "completed")
            local asked_turn2 = asked - before_t2

            -- 3. Widen parent back to full-access, then resume: Turn 3 write must succeed with 0 asks.
            assert(P:set("full-access"))
            local before_t3 = asked
            svc:resume(g.subagent_id, "turn 3 write after widening")
            assert(svc:wait(g.subagent_id, { timeout_ms = 10000 }).status == "completed")
            local asked_turn3 = asked - before_t3

            -- 4. Explicit read-only child started under read-only remains pinned when resumed under full-access.
            assert(P:set("read-only"))
            local ro = mare.subagent.start({
                prompt = "pinned read-only turn 1",
                permission = "read-only",
                permission_ceiling = "read-only",
                model = "presume/m",
            })
            local ro_id = ro:subagent_id()
            assert(svc:wait(ro_id, { timeout_ms = 10000 }).status == "completed")
            assert(P:set("full-access"))
            local before_pinned = asked
            svc:resume(ro_id, "pinned read-only turn 2 write attempt")
            assert(svc:wait(ro_id, { timeout_ms = 10000 }).status == "completed")
            local asked_pinned = asked - before_pinned

            return asked_turn2, asked_turn3, asked_pinned
            "#,
        )
        .await;

        assert_eq!(std::fs::read_to_string(tests_dir.join("turn1.txt")).unwrap(), "ok");
        assert!(!tests_dir.join("turn2-denied.txt").exists(), "narrowed resumed child must not write");
        assert!(asked_turn2 >= 1, "narrowed resumed child write must require parent approval");
        assert_eq!(asked_turn3, 0, "widened resumed general child must not prompt under full-access");
        assert_eq!(std::fs::read_to_string(tests_dir.join("turn3-allowed.txt")).unwrap(), "ok");
        assert!(!tests_dir.join("pinned-nope.txt").exists(), "pinned read-only resumed child must not write");
        assert!(asked_pinned >= 1, "pinned read-only resumed child must remain read-only under full-access parent");
        h.shutdown().await;
    })
    .await
}

/// Issue #1054:
/// When a subagent completed under a trusted project is later resumed after trust is revoked
/// (`project_trusted = false`), reopening it re-evaluates workspace trust so it cannot write.
#[tokio::test]
async fn resuming_completed_subagent_reevaluates_trust_revocation() {
    local(async {
        let env = TestEnv::new().await;
        let tests_dir = env.cwd.join("resumed-trust");
        std::fs::create_dir_all(&tests_dir).unwrap();
        let plugins_dir = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins_dir).unwrap();
        std::fs::write(
            plugins_dir.join("trust-resume-provider.lua"),
            format!(
                r#"return {{
  name = "trust-resume-provider",
  inject = {{ "llm" }},
  apply = function(ctx)
    local dir = {:?}
    ctx.llm:register_provider({{
      provider = "tresume",
      no_key = true,
      models = {{{{ model_id = "m", name = "TResume", reasoning = false, context_window = 128000, max_output = 4096 }}}},
      stream = function(req)
        local msgs = req.messages or {{}}
        local tail = msgs[#msgs]
        if tail and tail.role == "tool_result" then
          return {{ role = "assistant", stop_reason = "stop", content = {{{{ type = "text", text = "done" }}}} }}
        end
        local last = ""
        for i = #msgs, 1, -1 do
          local m = msgs[i]
          if m.role == "user" and not m.context_disclosure and not m.notification and type(m.content) == "table" then
            for _, b in ipairs(m.content) do
              if b.type == "text" and b.text then last = b.text; break end
            end
            if last ~= "" then break end
          end
        end
        local file = last:find("turn 1", 1, true) and (dir .. "/t1.txt") or (dir .. "/t2-untrusted.txt")
        return {{
          role = "assistant",
          stop_reason = "tool_use",
          content = {{{{ type = "tool_call", id = "tw-" .. tostring(#msgs), name = "write", arguments = {{ path = file, content = "ok" }} }}}},
        }}
      end,
    }})
  end,
}}"#,
                tests_dir.to_string_lossy()
            ),
        )
        .unwrap();

        let mut b1 = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(json!([{ "text": "unused" }]))
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "full-access" } } }));
        b1.opts.project_trusted = true;
        let h1 = b1.build().await;
        expose(&h1);
        let (parent_path, child_id): (String, String) = eval(
            &h1,
            r#"
            S:create()
            local svc = C.cordis:get("subagent")
            local c = svc:start({ type = "general", prompt = "turn 1", model = "tresume/m" })
            assert(svc:wait(c.subagent_id, { timeout_ms = 10000 }).status == "completed")
            local deadline = mare.task.now() + 5000
            local saw_end = false
            while mare.task.now() < deadline do
                for _, r in ipairs(S:list_records("subagent").data or {}) do
                    local d = type(r.data) == "table" and r.data or r
                    if d.subagent_id == c.subagent_id and d.event == "end" then
                        saw_end = true
                        break
                    end
                end
                if saw_end then break end
                mare.task.sleep(10)
            end
            assert(saw_end, "subagent end record must persist before shutdown")
            return S:info().path, c.subagent_id
            "#,
        )
        .await;
        assert_eq!(std::fs::read_to_string(tests_dir.join("t1.txt")).unwrap(), "ok");
        h1.shutdown().await;
        drop(h1);

        // Reload in an untrusted host: resumed child must re-evaluate trust as untrusted
        // even when config sets `preset = "full-access"`.
        let mut b2 = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(json!([{ "text": "unused" }]))
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "full-access" } } }));
        b2.opts.project_trusted = false;
        let h2 = b2.build().await;
        expose(&h2);
        global(&h2, "SAVED_PARENT", parent_path);
        global(&h2, "CHILD_ID", child_id);
        let (asked, status): (usize, String) = eval(
            &h2,
            r#"
            local asked = 0
            C.cordis:get("policy"):voter("tool/approval", function()
                asked = asked + 1
                return { decision = "deny", reason = "untrusted workspace" }
            end)
            S:load({ path = SAVED_PARENT })
            local svc = C.cordis:get("subagent")
            svc:resume(CHILD_ID, "turn 2 untrusted")
            local res = svc:wait(CHILD_ID, { timeout_ms = 10000 })
            return asked, res.status
            "#,
        )
        .await;
        assert_eq!(status, "completed");
        assert!(asked >= 1, "resumed child under untrusted workspace must gate write via approval");
        assert!(!tests_dir.join("t2-untrusted.txt").exists(), "untrusted resumed child must not write");
        h2.shutdown().await;
    })
    .await
}

/// Cross-process disk resume of a persisted `explore` subagent on a fresh host under a parent
/// with default `ask` approval policy must preserve `approval_policy = "never"` and its ceiling:
/// write/escalation attempts are deterministically denied with 0 parent approval popups and
/// without creating the target file.
#[tokio::test]
async fn resuming_persisted_explore_subagent_from_disk_keeps_non_interactive_approval_policy() {
    local(async {
        let env = TestEnv::new().await;
        install_echo_tool_result_provider(&env);
        let target = env.cwd.join("disk-resumed-explore-should-not-exist.txt");

        let mut b1 = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(json!([{ "text": "unused" }]))
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "full-access" } } }));
        b1.opts.project_trusted = true;
        let h1 = b1.build().await;
        expose(&h1);
        let (parent_path, child_id): (String, String) = eval(
            &h1,
            r#"
            S:create()
            local svc = C.cordis:get("subagent")
            local c = svc:start({ type = "explore", prompt = "turn 1 inspect", model = "echotr/m" })
            assert(svc:wait(c.subagent_id, { timeout_ms = 10000 }).status == "completed")
            local deadline = mare.task.now() + 5000
            local saw_end = false
            while mare.task.now() < deadline do
                for _, r in ipairs(S:list_records("subagent").data or {}) do
                    local d = type(r.data) == "table" and r.data or r
                    if d.subagent_id == c.subagent_id and d.event == "end" then
                        saw_end = true
                        break
                    end
                end
                if saw_end then break end
                mare.task.sleep(10)
            end
            assert(saw_end, "subagent end record must persist before shutdown")
            return S:info().path, c.subagent_id
            "#,
        )
        .await;
        h1.shutdown().await;
        drop(h1);

        // Fresh host with default `ask` approval policy: resuming the persisted `explore` child
        // from disk must keep `approval_policy = "never"` and deny escalation without prompting.
        let mut b2 = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(json!([{ "text": "unused" }]))
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "full-access" } } }));
        b2.opts.project_trusted = true;
        let h2 = b2.build().await;
        expose(&h2);
        global(&h2, "SAVED_PARENT", parent_path);
        global(&h2, "CHILD_ID", child_id);
        global(&h2, "TARGET_PATH", target.to_string_lossy().to_string());
        let (status, asks_json, out_text): (String, String, String) = eval(
            &h2,
            r#"
            ASKS = {}
            mare.ui.connected = function() return true end
            mare.ui.approve = function(o)
                ASKS[#ASKS + 1] = tostring(o and o.reason or "")
                -- Even if the parent UI would allow, disk-resumed explore must never ask or write.
                return "allow"
            end
            mare.ui.input = function() return nil end
            S:load({ path = SAVED_PARENT })
            local svc = C.cordis:get("subagent")
            svc:resume(CHILD_ID, "ESCALATE:" .. TARGET_PATH)
            local res = svc:wait(CHILD_ID, { timeout_ms = 15000 })
            return tostring(res.status), mare.json.encode(mare.json.array(ASKS)), tostring(res.text or "")
            "#,
        )
        .await;
        assert_eq!(status, "completed");
        let asks: Vec<Value> = serde_json::from_str(&asks_json).unwrap();
        assert!(
            asks.is_empty(),
            "disk-resumed explore must deny write escalation with 0 parent approval popups: {asks:?}"
        );
        let tr: Vec<Value> = serde_json::from_str(&out_text).unwrap();
        assert_eq!(tr.len(), 1, "{tr:?}");
        assert_eq!(tr[0]["is_error"], true, "disk-resumed explore must deterministically deny escalation: {tr:?}");
        assert!(!target.exists(), "disk-resumed explore must not create write target");
        h2.shutdown().await;
    })
    .await
}

/// Regression: resuming a `general` subagent started with `approval_policy_ceilings = { "untrusted" }`
/// and nested `config.plugins.approvals.policy = "never"` (no top-level `approval_policy`) under a
/// default `ask` parent must not widen its approval policy to `"untrusted"`: write/escalation
/// attempts on the resumed child must be denied deterministically with 0 parent approval popups.
#[tokio::test]
async fn resuming_general_subagent_keeps_nested_never_approval_policy_under_untrusted_ceiling() {
    local(async {
        let env = TestEnv::new().await;
        install_echo_tool_result_provider(&env);
        let target = env.cwd.join("resumed-nested-never-should-not-exist.txt");

        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(json!([{ "text": "unused" }]))
            .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "auto" } } }))
            .args(json!({ "no_session": true }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "TARGET_PATH", target.to_string_lossy().to_string());

        let (status, asks_json, out_text): (String, String, String) = eval(
            &h,
            r#"
            ASKS = {}
            mare.ui.connected = function() return true end
            mare.ui.approve = function(o)
                ASKS[#ASKS + 1] = tostring(o and o.reason or "")
                return "allow"
            end
            mare.ui.input = function() return nil end
            local svc = C.cordis:get("subagent")
            local c = mare.subagent.start({
                type = "general",
                prompt = "turn 1",
                model = "echotr/m",
                approval_policy_ceilings = { "untrusted" },
                config = {
                    plugins = {
                        approvals = { policy = "never" },
                    },
                },
            })
            local cid = c:subagent_id()
            local r1 = svc:wait(cid, { timeout_ms = 15000 })
            assert(r1.status == "completed", tostring(r1.error or r1.status))
            svc:resume(cid, "ESCALATE:" .. TARGET_PATH)
            local r2 = svc:wait(cid, { timeout_ms = 15000 })
            return tostring(r2.status), mare.json.encode(mare.json.array(ASKS)), tostring(r2.text or "")
            "#,
        )
        .await;
        assert_eq!(status, "completed");
        let asks: Vec<Value> = serde_json::from_str(&asks_json).unwrap();
        assert!(
            asks.is_empty(),
            "resumed child with nested approvals.policy=never must deny escalation with 0 parent approval popups: {asks:?}"
        );
        let tr: Vec<Value> = serde_json::from_str(&out_text).unwrap();
        assert_eq!(tr.len(), 1, "{tr:?}");
        assert_eq!(
            tr[0]["is_error"], true,
            "resumed child with nested approvals.policy=never must deterministically deny escalation: {tr:?}"
        );
        assert!(!target.exists(), "resumed child with nested approvals.policy=never must not create write target");
        h.shutdown().await;
    })
    .await
}

/// Regression: when the parent has configured `plugins.approvals.policy = "never"`, switches its
/// live policy to `"ask"` (e.g. via `/approval ask`), and starts a `general` subagent with
/// `approval_policy_ceilings = { "untrusted" }` and no explicit child `approval_policy`, both the
/// initial run and an in-memory resume must keep the inherited configured `"never"` policy rather
/// than synthesizing `approval_policy = "untrusted"` before parent config inheritance.
#[tokio::test]
async fn resuming_general_subagent_keeps_inherited_never_policy_when_parent_live_policy_is_ask() {
    local(async {
        let env = TestEnv::new().await;
        install_echo_tool_result_provider(&env);
        let target_start = env.cwd.join("inherited-never-start-should-not-exist.txt");
        let target_resume = env.cwd.join("inherited-never-resume-should-not-exist.txt");

        let mut b = env
            .host()
            .builtins(SUBAGENT_BUILTINS)
            .user_plugins()
            .faux(json!([{ "text": "unused" }]))
            .config(json!({
                "plugins": {
                    "permissions": { "enabled": true, "preset": "auto" },
                    "approvals": { "policy": "never" }
                }
            }))
            .args(json!({ "no_session": true }));
        b.opts.project_trusted = true;
        let h = b.build().await;
        expose(&h);
        global(&h, "TARGET_START", target_start.to_string_lossy().to_string());
        global(&h, "TARGET_RESUME", target_resume.to_string_lossy().to_string());

        let (start_status, start_asks_json, start_out, resume_status, resume_asks_json, resume_out): (
            String,
            String,
            String,
            String,
            String,
            String,
        ) = eval(
            &h,
            r#"
            ASKS = {}
            mare.ui.connected = function() return true end
            mare.ui.approve = function(o)
                ASKS[#ASKS + 1] = tostring(o and o.reason or "")
                return "allow"
            end
            mare.ui.input = function() return nil end
            C.cordis:get("approvals"):set("ask")
            local svc = C.cordis:get("subagent")
            local c = mare.subagent.start({
                type = "general",
                prompt = "ESCALATE:" .. TARGET_START,
                model = "echotr/m",
                approval_policy_ceilings = { "untrusted" },
            })
            local cid = c:subagent_id()
            local r1 = svc:wait(cid, { timeout_ms = 15000 })
            local asks1 = mare.json.encode(mare.json.array(ASKS))
            ASKS = {}
            svc:resume(cid, "ESCALATE:" .. TARGET_RESUME)
            local r2 = svc:wait(cid, { timeout_ms = 15000 })
            local asks2 = mare.json.encode(mare.json.array(ASKS))
            return tostring(r1.status), asks1, tostring(r1.text or ""), tostring(r2.status), asks2, tostring(r2.text or "")
            "#,
        )
        .await;
        assert_eq!(start_status, "completed");
        let start_asks: Vec<Value> = serde_json::from_str(&start_asks_json).unwrap();
        assert!(start_asks.is_empty(), "initial start must keep inherited never policy: {start_asks:?}");
        let start_tr: Vec<Value> = serde_json::from_str(&start_out).unwrap();
        assert_eq!(start_tr.len(), 1, "{start_tr:?}");
        assert_eq!(start_tr[0]["is_error"], true, "initial start must deterministically deny escalation: {start_tr:?}");
        assert!(!target_start.exists(), "initial start must not create write target");

        assert_eq!(resume_status, "completed");
        let resume_asks: Vec<Value> = serde_json::from_str(&resume_asks_json).unwrap();
        assert!(
            resume_asks.is_empty(),
            "in-memory resume must keep inherited never policy with 0 parent approval popups: {resume_asks:?}"
        );
        let resume_tr: Vec<Value> = serde_json::from_str(&resume_out).unwrap();
        assert_eq!(resume_tr.len(), 2, "{resume_tr:?}");
        assert_eq!(
            resume_tr[1]["is_error"], true,
            "in-memory resume must deterministically deny escalation: {resume_tr:?}"
        );
        assert!(
            resume_tr[1]["text"].as_str().is_some_and(|t| t.contains("approval policy never")),
            "in-memory resume must deny via approval policy never: {resume_tr:?}"
        );
        assert!(!target_resume.exists(), "in-memory resume must not create write target");
        h.shutdown().await;
    })
    .await
}
