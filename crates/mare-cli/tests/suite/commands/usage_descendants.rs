//! Subagent spend in the parent's usage: rolled up once per finished child run, saved, recounted.

use super::*;

/// Every request answers with 1000 input tokens at $1 per million.
const REQUEST_COST: f64 = 0.001;

/// A priced provider and two tools for every host of the tree. The first user message names the
/// script; each step is one request. `await` holds the reply until that mark exists, `mark` is
/// written when the request arrives, `hold` never answers (it ends when the request is cancelled).
/// A child's slow `subagent/completed` listener leaves time for a completion notice to wake it.
const FIXTURE: &str = r#"
local DIR = %DIR%
local function path(mark) return DIR .. "/" .. mark end
local function call(name, arguments) return { call = { name = name, arguments = arguments or {} } } end
local function leaf(wait) return call("subagent", { prompt = "leaf-task", wait = wait }) end
local SCRIPTS = {
  ["root-task"] = {},
  ["side-task"] = { call("side_note"), {} },
  ["side-question"] = {},
  ["middle-foreground"] = { call("subagent", { prompt = "quick-task", wait = true }), {} },
  ["middle-background"] = { leaf(false), { await = "leaf-held" } },
  ["middle-held"] = { leaf(false), { await = "leaf-held", mark = "middle-held", hold = true } },
  ["leaf-task"] = { call("ping"), { mark = "leaf-held", hold = true } },
  ["quick-task"] = {},
  ["gated-task"] = { { await = "release" } },
}
return {
  name = "spend-fixture",
  inject = { "llm", "tools" },
  apply = function(ctx)
    if mare.mode == "child" then
      ctx:on("subagent/completed", function() mare.task.sleep(100) end)
    end
    ctx.llm:register_provider({
      provider = "spend", no_key = true,
      models = { { model_id = "m", name = "Spend", context_window = 100000, max_output = 4096, cost = { input = 1, output = 1 } } },
      stream = function(req)
        local script, turn = nil, 1
        for _, m in ipairs(req.messages) do
          if m.role == "assistant" then turn = turn + 1 end
          for _, b in ipairs(m.role == "user" and m.content or {}) do
            script = script or SCRIPTS[b.text]
          end
        end
        local step = (script or SCRIPTS["root-task"])[turn] or {}
        while step.await and not mare.fs.read(path(step.await)) do mare.task.sleep(10, req.cancel) end
        if step.mark then mare.fs.write(path(step.mark), "x") end
        if step.hold then
          mare.task.sleep(600000, req.cancel)
          error("aborted")
        end
        local content = step.call and { { type = "tool_call", id = "call-" .. turn, name = step.call.name, arguments = step.call.arguments } }
          or { { type = "text", text = "done" } }
        return { role = "assistant", content = content, stop_reason = step.call and "tool_use" or "stop",
          usage = { input = 1000, output = 0, cache_read = 0, cache_write = 0 } }
      end,
    })
    local parameters = { type = "object", properties = {}, additionalProperties = false }
    ctx.tools:register("ping", { description = "ping", side_effect = "read", parameters = parameters,
      execute = function() return { content = "pong" } end })
    ctx.tools:register("side_note", { description = "one side request", side_effect = "read", parameters = parameters,
      execute = function()
        ctx.llm:complete({ purpose = "btw", tools = {},
          messages = { { role = "user", content = { { type = "text", text = "side-question" } } } } })
        return { content = "noted" }
      end })
  end,
}
"#;

struct Tree {
    env: TestEnv,
}

impl Tree {
    async fn new() -> Self {
        let env = TestEnv::new().await;
        let plugins = env.config_dir().join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        let dir = serde_json::to_string(&env.home.path().to_string_lossy()).unwrap();
        std::fs::write(plugins.join("spend-fixture.lua"), FIXTURE.replace("%DIR%", &dir)).unwrap();
        Self { env }
    }

    async fn host(&self, resume: bool) -> std::sync::Arc<mare_host::Host> {
        let b = self
            .env
            .host()
            .builtins(&["subagent", "agents", "usage", "status"])
            .user_plugins()
            .config(json!({ "model": "spend/m" }));
        let h = if resume { b.resume() } else { b }.build_exposed().await;
        fake_ui(&h).await;
        for (name, service) in [("U", "usage"), ("CM", "commands")] {
            global(&h, name, h.service_table(service).unwrap());
        }
        h
    }

    fn mark(&self, name: &str) -> std::path::PathBuf {
        self.env.home.path().join(name)
    }

    async fn wait_mark(&self, name: &str) {
        let path = self.mark(name);
        wait_until(WAIT_SECS, name, || {
            let path = path.clone();
            async move { path.exists() }
        })
        .await;
    }
}

/// The parent's totals once `runs` child runs have been counted and saved.
async fn totals_after(h: &std::sync::Arc<mare_host::Host>, runs: i64) -> Value {
    wait_until(WAIT_SECS, "the child run to be counted", || {
        let h = h.clone();
        async move { eval::<i64>(&h, r#"return #S:list_records("usage/descendant-v1").data"#).await >= runs }
    })
    .await;
    totals(h).await
}

async fn totals(h: &mare_host::Host) -> Value {
    serde_json::from_str(&eval::<String>(h, "return mare.json.encode(U:totals())").await).unwrap()
}

fn assert_cost(value: &Value, requests: i64) {
    let cost = value["cost"].as_f64().unwrap();
    assert!((cost - requests as f64 * REQUEST_COST).abs() < 1e-9, "expected {requests} requests' cost: {value}");
}

fn descendant_records(path: &str) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["kind"] == "usage/descendant-v1")
        .collect()
}

async fn session_path(h: &mare_host::Host) -> String {
    eval(h, "return S:info().path").await
}

#[tokio::test]
async fn subagent_spend_rolls_up_into_parent_usage_and_survives_resume() {
    local(async {
        let tree = Tree::new().await;
        let h = tree.host(false).await;
        h.prompt("root-task", json!({})).await.unwrap();
        exec(&h, r#"mare.subagent.start({ prompt = "side-task" }):wait()"#).await;
        let before = totals_after(&h, 1).await;
        // two conversation requests and the side request
        assert_eq!((&before["descendants"]["runs"], &before["descendants"]["requests"]), (&json!(1), &json!(3)));
        assert_eq!((&before["requests"], &before["input"]), (&json!(1), &json!(1000)), "own counts stay the session's");
        assert_cost(&before["descendants"], 3);
        assert_cost(&before, 4);
        for command in ["/usage", "/status"] {
            exec(&h, &format!("CM:run('{command}')")).await;
            let overlay = last_overlay(&h).await;
            assert!(overlay.contains("1 run · 3 requests · 3.0k tokens · $0.0030"), "{command}: {overlay}");
            assert!(overlay.contains("$0.0040"), "{command}: {overlay}");
        }
        exec(&h, "S:set_leaf(S:entries()[1].entry_id)").await;
        assert_eq!(totals(&h).await["descendants"], before["descendants"], "/tree navigation keeps the totals");
        let path = session_path(&h).await;
        h.shutdown().await;
        assert_eq!(descendant_records(&path).len(), 1);

        let h = tree.host(true).await;
        assert_eq!(session_path(&h).await, path);
        let after = totals(&h).await;
        assert_eq!(after["descendants"], before["descendants"]);
        assert_cost(&after, 4);
        assert_eq!(eval::<i64>(&h, "return U:spent().requests").await, 0, "recounted usage is not spent again");
        h.shutdown().await;
    })
    .await
}

/// Codex `ext/goal/tests/goal_extension_backend.rs:450`
/// (`spawned_descendant_usage_exhausts_root_goal_budget_once`): a child's and a grandchild's
/// requests reach the root once. The background case is mare's own: a grandchild still running
/// when its parent's turn ends is stopped first, what it spent still arrives, and its end does not
/// wake the child for another request.
#[tokio::test]
async fn nested_subagent_spend_counts_once_at_the_root() {
    local(async {
        // (script, requests of the child and the grandchild)
        for script in ["middle-foreground", "middle-background"] {
            let tree = Tree::new().await;
            let h = tree.host(false).await;
            h.prompt("root-task", json!({})).await.unwrap();
            exec(
                &h,
                &format!(r#"assert(mare.subagent.start({{ prompt = "{script}" }}):wait().status == "completed")"#),
            )
            .await;
            let after = totals_after(&h, 1).await;
            let d = &after["descendants"];
            assert_eq!((&d["runs"], &d["requests"]), (&json!(1), &json!(3)), "{script}: {after}");
            assert_cost(&after, 4);
            let path = session_path(&h).await;
            h.shutdown().await;
            assert_eq!(descendant_records(&path).len(), 1, "{script}");
        }
    })
    .await
}

/// A cancelled run still reports what it spent, its cancelled subagent included. Kimi Code
/// `agent-core-v2/test/features/subagent/session/mirrorAgentRun.test.ts:291`
#[tokio::test]
async fn cancelled_subagent_spend_is_still_counted() {
    local(async {
        // (script, the mark of its held request, completed requests in the tree)
        for (script, held, requests) in [("leaf-task", "leaf-held", 1), ("middle-held", "middle-held", 2)] {
            let tree = Tree::new().await;
            let h = tree.host(false).await;
            h.prompt("root-task", json!({})).await.unwrap();
            exec(&h, &format!(r#"CHILD = mare.subagent.start({{ prompt = "{script}" }})"#)).await;
            tree.wait_mark(held).await;
            exec(&h, "mare.subagent.cancel(CHILD:subagent_id()) pcall(CHILD.wait, CHILD)").await;
            let after = totals_after(&h, 1).await;
            assert_eq!(after["descendants"]["requests"], json!(requests), "{script}: {after}");
            assert_cost(&after, 1 + requests);
            let path = session_path(&h).await;
            h.shutdown().await;
            let records = descendant_records(&path);
            assert_eq!((records.len(), &records[0]["data"]["status"]), (1, &json!("cancelled")), "{script}");
        }
    })
    .await
}

/// The roll-up is anchored where the parent is when the run ends, so a fork before that point
/// leaves it out, also when the run started on another branch.
#[tokio::test]
async fn fork_keeps_descendant_spend_on_the_kept_path() {
    local(async {
        let tree = Tree::new().await;
        let h = tree.host(false).await;
        h.prompt("root-task", json!({})).await.unwrap();
        h.prompt("second question", json!({})).await.unwrap();
        exec(&h, r#"mare.subagent.start({ prompt = "quick-task" }):wait()"#).await;
        totals_after(&h, 1).await;
        h.prompt("third question", json!({})).await.unwrap();
        exec(
            &h,
            r#"
            ORIGINAL = S:info()
            function QUESTION(text)
              for _, e in ipairs(S:entries()) do
                local m = e.message
                if m and m.role == "user" and m.content[1].text == text then return e.entry_id end
              end
            end
            -- descendant runs a fork before `text` (nil: the whole branch) counts
            function FORKED(text)
              S:fork({ session_id = ORIGINAL.session_id, before_item_id = text and QUESTION(text) })
              local d = U:totals().descendants
              S:load({ path = ORIGINAL.path })
              return d and d.runs or 0
            end"#,
        )
        .await;
        let counts: (i64, i64, i64) =
            eval(&h, r#"return FORKED("second question"), FORKED("third question"), FORKED()"#).await;
        assert_eq!(counts, (0, 1, 1));

        // Branch X ends at the third answer and starts a child; branch Y goes on from the first
        // answer, and the child ends there.
        exec(
            &h,
            r#"
            BRANCH_X = S:info().leaf_entry_id
            CHILD = mare.subagent.start({ prompt = "gated-task" })
            local first_answer
            for _, e in ipairs(S:entries()) do
              if not first_answer and e.message and e.message.role == "assistant" then first_answer = e.entry_id end
            end
            S:set_leaf(first_answer)"#,
        )
        .await;
        h.prompt("other branch", json!({})).await.unwrap();
        std::fs::write(tree.mark("release"), "x").unwrap();
        exec(&h, "CHILD:wait()").await;
        totals_after(&h, 2).await;
        let counts: (i64, i64) = eval(
            &h,
            r#"
            local branch_y = S:info().leaf_entry_id
            local function forked(leaf)
              S:set_leaf(leaf)
              return FORKED()
            end
            return forked(BRANCH_X), forked(branch_y)"#,
        )
        .await;
        // X keeps the first child only, Y the second child only
        assert_eq!(counts, (1, 1));
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn session_paths_use_native_separator() {
    local(async {
        let tree = Tree::new().await;
        let h = tree.host(false).await;
        h.prompt("root-task", json!({})).await.unwrap();
        let (planned, listed_dirs): (String, Vec<String>) = eval(
            &h,
            r#"
            local orig_sep = mare.fs.sep
            local orig_list = mare.fs.list
            local orig_store_list = mare.store.list
            local captured = {}
            mare.fs.sep = "\\"
            local planned = require("mare_lib").session_file_path([[C:\state\sessions\--proj--]], "12345678-aaaa")
            mare.fs.list = function(p)
                if p == mare.store.root then
                    return { { name = "--proj--", kind = "dir" } }
                end
                return orig_list(p)
            end
            mare.store.list = function(p)
                captured[#captured + 1] = p
                return {}, {}
            end
            S:list({ all = true })
            mare.store.list = orig_store_list
            mare.fs.list = orig_list
            mare.fs.sep = orig_sep
            return planned, captured
            "#,
        )
        .await;
        assert!(
            planned.starts_with(r"C:\state\sessions\--proj--\"),
            "session_file_path must join with mare.fs.sep: {planned}"
        );
        assert!(
            listed_dirs.iter().any(|d| d.ends_with(r"\--proj--"))
                && !listed_dirs.iter().any(|d| d.ends_with("/--proj--")),
            "session.list({{ all = true }}) must join with mare.fs.sep: {listed_dirs:?}"
        );
        h.shutdown().await;
    })
    .await
}
