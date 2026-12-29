//! Issue #1162: an untyped child started with explicit read-only narrowing
//! (`permission`/`permission_ceiling = "read-only"`, read-only preset `config`, like the `/review`
//! reviewer) must stay read-only when it is resumed, whether the resume finds it in memory or
//! reopens its transcript from disk on a fresh host.

use super::skills_selection::{install_skills, listed};
use super::*;

/// Provider `ronarrow/m`: a user prompt `WRITE:<path>` makes the model call `write` on `<path>`;
/// after a tool result it finishes with a JSON array of `{ is_error, text }` for every tool result;
/// a user prompt `SYSTEM?` makes it answer with the system prompt it was sent.
pub(super) fn install_write_provider(env: &TestEnv) {
    let plugins_dir = env.config_dir().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("ro-narrow-provider.lua"),
        r#"return {
  name = "ro-narrow-provider",
  inject = { "llm" },
  apply = function(ctx)
    ctx.llm:register_provider({
      provider = "ronarrow",
      no_key = true,
      models = {{ model_id = "m", name = "RoNarrow", reasoning = false, context_window = 128000, max_output = 4096 }},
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
        if last == "SYSTEM?" then
          return { role = "assistant", stop_reason = "stop", content = {{ type = "text", text = tostring(req.system or "") }} }
        end
        local path = last:match("WRITE:(%S+)")
        if path then
          return {
            role = "assistant",
            stop_reason = "tool_use",
            content = {{ type = "tool_call", id = "w-" .. tostring(#msgs), name = "write", arguments = { path = path, content = "written" } }},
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

/// Start a reviewer-like untyped child with the same `mare.subagent.start` call shape as
/// `review/runner.lua` (no service watcher, so no `subagent` end record), and wait for it.
const START_REVIEWER: &str = r#"
    local h = mare.subagent.start({
        prompt = "turn 1 inspect",
        model = "ronarrow/m",
        label = "review",
        permission = "read-only",
        permission_ceiling = "read-only",
        config = { plugins = { permissions = { enabled = true, preset = "read-only" } } },
    })
    local id = h:subagent_id()
    local svc = C.cordis:get("subagent")
    assert(svc:wait(id, { timeout_ms = 10000 }).status == "completed")
"#;

/// Resume the child named `review` with a write prompt, under a parent approval voter that
/// denies and counts; returns status, approval count and the child's final text.
const RESUME_AND_WRITE: &str = r#"
    local asked = 0
    C.cordis:get("policy"):voter("tool/approval", function()
        asked = asked + 1
        return { decision = "deny", reason = "denied by parent policy" }
    end)
    local svc = C.cordis:get("subagent")
    local info = svc:resume("review", "WRITE:" .. TARGET_PATH)
    local res = svc:wait(info.subagent_id, { timeout_ms = 15000 })
    return tostring(res.status), asked, tostring(res.text or "")
"#;

fn full_access_host(env: &TestEnv) -> HostBuilder {
    let mut b = env
        .host()
        .builtins(SUBAGENT_BUILTINS)
        .user_plugins()
        .faux(json!([{ "text": "unused" }]))
        .config(json!({ "plugins": { "permissions": { "enabled": true, "preset": "full-access" } } }));
    b.opts.project_trusted = true;
    b
}

/// Issue #1162: a disk resume (fresh host, no in-memory entry) of the same child must keep the
/// read-only narrowing it was started with: the write is not performed. Codex likewise reapplies
/// the role saved with the thread on a rollout resume
/// (codex-rs/core/src/agent/control/spawn.rs:1219); ported from the cold-resume case
/// codex-rs/core/tests/suite/multi_agent_resume.rs:179.
#[tokio::test]
async fn disk_resume_keeps_untyped_read_only_narrowing() {
    local(async {
        let env = TestEnv::new().await;
        install_write_provider(&env);
        let target = env.cwd.join("disk-resumed-reviewer-should-not-exist.txt");

        let h1 = full_access_host(&env).build().await;
        expose(&h1);
        let parent_path: String = eval(&h1, &format!("S:create()\n{START_REVIEWER}\nreturn S:info().path")).await;
        h1.shutdown().await;
        drop(h1);

        let h2 = full_access_host(&env).build().await;
        expose(&h2);
        global(&h2, "SAVED_PARENT", parent_path);
        global(&h2, "TARGET_PATH", target.to_string_lossy().to_string());
        let (status, asked, text): (String, usize, String) = eval(
            &h2,
            &format!(
                "S:load({{ path = SAVED_PARENT }})\nassert(mare.subagent.get(\"review\") == nil)\n{RESUME_AND_WRITE}"
            ),
        )
        .await;
        assert_eq!(status, "completed");
        assert!(
            !target.exists(),
            "disk-resumed read-only reviewer must not write (asked={asked}, text={text}); file content={:?}",
            std::fs::read_to_string(&target).ok()
        );
        h2.shutdown().await;
    })
    .await
}

/// Same host, resume by label `"review"` (as the model would call `subagent_resume`): before the
/// fix the label missed the in-memory lookup and reopened the transcript from disk; now it
/// resolves to the live child and keeps its start spec. Either way the child must stay read-only.
#[tokio::test]
async fn same_host_resume_by_label_keeps_untyped_read_only_narrowing() {
    local(async {
        let env = TestEnv::new().await;
        install_write_provider(&env);
        let target = env.cwd.join("label-resumed-reviewer-should-not-exist.txt");
        let h = full_access_host(&env).build().await;
        expose(&h);
        global(&h, "TARGET_PATH", target.to_string_lossy().to_string());
        let (status, asked, text): (String, usize, String) =
            eval(&h, &format!("S:create()\n{START_REVIEWER}\n{RESUME_AND_WRITE}")).await;
        assert_eq!(status, "completed");
        assert!(!target.exists(), "label-resumed read-only reviewer must not write (asked={asked}, text={text})");
        h.shutdown().await;
    })
    .await
}

/// Same host, resume by label: the child is still in memory, so it resumes from its start spec
/// like a resume by id, keeping a custom `system` prompt it was started with, which its
/// transcript on disk does not carry. Codex
/// resumes a live thread before falling back to its rollout
/// (codex-rs/core/src/agent/control/resume.rs:112-123).
#[tokio::test]
async fn same_host_resume_by_label_keeps_start_system_prompt() {
    local(async {
        let env = TestEnv::new().await;
        install_write_provider(&env);
        let h = full_access_host(&env).build().await;
        expose(&h);
        let text: String = eval(
            &h,
            r#"
            S:create()
            local h = mare.subagent.start({
                prompt = "turn 1 inspect",
                model = "ronarrow/m",
                label = "review",
                system = "REVIEW-RUBRIC-MARKER",
                permission = "read-only",
                permission_ceiling = "read-only",
            })
            local svc = C.cordis:get("subagent")
            assert(svc:wait(h:subagent_id(), { timeout_ms = 10000 }).status == "completed")
            local info = svc:resume("review", "SYSTEM?")
            local res = svc:wait(info.subagent_id, { timeout_ms = 15000 })
            assert(res.status == "completed", tostring(res.status))
            return tostring(res.text or "")
            "#,
        )
        .await;
        assert!(text.contains("REVIEW-RUBRIC-MARKER"), "label resume lost the start system prompt: {text:?}");
        h.shutdown().await;
    })
    .await
}

/// A disk resume (fresh host) of a built-in `explore` child rebuilds its role on top of the
/// default prompt, like the start path: the resumed child still gets its role, its cwd and the
/// project's AGENTS.md. Codex reapplies the saved role on a rollout resume
/// (codex-rs/core/src/agent/control/spawn.rs:1219) over the full base prompt
/// (codex-rs/core/src/agent/role.rs:187-188).
#[tokio::test]
async fn disk_resume_of_explore_keeps_its_role_over_the_default_prompt() {
    local(async {
        let env = TestEnv::new().await;
        install_write_provider(&env);
        std::fs::write(env.cwd.join("AGENTS.md"), "RESUMED-EXPLORE-AGENTS-MARKER\n").unwrap();

        let h1 = full_access_host(&env).build().await;
        expose(&h1);
        let parent_path: String = eval(
            &h1,
            r#"
            S:create()
            local svc = C.cordis:get("subagent")
            local child = svc:start({ type = "explore", name = "explorer", prompt = "turn 1 inspect", model = "ronarrow/m" })
            assert(svc:wait(child.subagent_id, { timeout_ms = 10000 }).status == "completed")
            return S:info().path
            "#,
        )
        .await;
        h1.shutdown().await;
        drop(h1);

        let h2 = full_access_host(&env).build().await;
        expose(&h2);
        global(&h2, "SAVED_PARENT", parent_path);
        let text: String = eval(
            &h2,
            r#"
            S:load({ path = SAVED_PARENT })
            assert(mare.subagent.get("explorer") == nil)
            local svc = C.cordis:get("subagent")
            local info = svc:resume("explorer", "SYSTEM?")
            local res = svc:wait(info.subagent_id, { timeout_ms = 15000 })
            assert(res.status == "completed", tostring(res.status))
            return tostring(res.text or "")
            "#,
        )
        .await;
        for needle in ["Inspect the repository without modifying it.", "<cwd>", "RESUMED-EXPLORE-AGENTS-MARKER"] {
            assert!(text.contains(needle), "disk-resumed explore child lost {needle:?}: {text:?}");
        }
        h2.shutdown().await;
    })
    .await
}

/// A disk resume (fresh host) offers the child the skills it was started with: the type's
/// selection, a start option that offers none on a type without a selection (which must not widen
/// to the whole catalog, the class of issues #1111 and #1162), and a start option over the type's.
/// The last child was started before its type had a selection: it takes the type's current one.
/// Ports the restart part of dim crates/dim-app-server/tests/transport_flow/host_config/skills.rs:563
/// (a_selection_holds_every_surface_after_refresh_branches_forks_and_restart).
#[tokio::test]
async fn disk_resume_keeps_the_skills_selection() {
    local(async {
        let env = TestEnv::new().await;
        install_write_provider(&env);
        install_skills(&env);

        let h1 = full_access_host(&env).build().await;
        expose(&h1);
        let parent_path: String = eval(
            &h1,
            r#"
            S:create()
            local svc = C.cordis:get("subagent")
            svc:register_type({ name = "narrow", description = "d", skills = { "alpha" } })
            svc:register_type({ name = "later", description = "d" })
            local function start(name, opts)
                opts.name, opts.prompt, opts.model = name, "turn 1 inspect", "ronarrow/m"
                assert(svc:wait(svc:start(opts).subagent_id, { timeout_ms = 10000 }).status == "completed")
            end
            start("by-type", { type = "narrow" })
            start("offered-none", { type = "general", skills = {} })
            start("by-start", { type = "narrow", skills = { "beta" } })
            start("before-selection", { type = "later" })
            return S:info().path
            "#,
        )
        .await;
        h1.shutdown().await;
        drop(h1);

        let h2 = full_access_host(&env).build().await;
        expose(&h2);
        global(&h2, "SAVED_PARENT", parent_path);
        exec(
            &h2,
            r#"
            S:load({ path = SAVED_PARENT })
            local svc = C.cordis:get("subagent")
            svc:register_type({ name = "narrow", description = "d", skills = { "alpha" } })
            svc:register_type({ name = "later", description = "d", skills = { "beta" } })
            function RESUMED(name)
                assert(mare.subagent.get(name) == nil)
                local res = svc:wait(svc:resume(name, "SYSTEM?").subagent_id, { timeout_ms = 15000 })
                assert(res.status == "completed", tostring(res.status))
                return res.text
            end"#,
        )
        .await;
        for (name, want) in [
            ("by-type", vec!["alpha"]),
            ("offered-none", vec![]),
            ("by-start", vec!["beta"]),
            ("before-selection", vec!["beta"]),
        ] {
            let system: String = eval(&h2, &format!("return RESUMED({name:?})")).await;
            assert!(system.contains("<cwd>"), "{name}: {system}");
            assert_eq!(listed(&system), want, "{name}: {system}");
        }
        h2.shutdown().await;
    })
    .await
}
