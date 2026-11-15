//! Sub-agent events in the parent: child lifecycle events, and a child's approvals answered by
//! the parent's dialog one at a time. The dialog itself is the `agent-approvals` plugin's
//! (`agent/approval-dialog`); the queue, the fail-closed answers, the rule snapshot and the
//! report stay here.

use std::sync::Arc;

use mlua::{MultiValue, Value};

use crate::Host;
use crate::approvals::{approval_queue, child_events, proposed_rule, shared_rule};

impl Host {
    /// Child-agent lifecycle (mare.agent.spawn) → `agent/child-start {id, label}` /
    /// `agent/child-end {id, ok}` on this host's kernel.
    pub(crate) fn forward_child_events(self: &Arc<Self>) {
        let rx = self
            .lua()
            .app_data_ref::<child_events::ChildEventsRx>()
            .and_then(|r| r.0.lock().ok().and_then(|mut g| g.take()));
        let Some(mut rx) = rx else { return };
        // child approvals: answered one at a time, in arrival order (queued, never dropped)
        // (the waiting ones are announced as `agent/approval-queue`, see approval_queue.rs)
        let (atx, mut arx) = tokio::sync::mpsc::unbounded_channel::<(u64, child_events::ChildApproval)>();
        let queue = std::rc::Rc::new(approval_queue::ApprovalQueue::default());
        let weak = Arc::downgrade(self);
        let q = queue.clone();
        tokio::task::spawn_local(async move {
            while let Some((ticket, a)) = arx.recv().await {
                q.remove(ticket);
                match weak.upgrade() {
                    Some(h) => {
                        h.kernel.emit_json("agent/approval-queue", q.event()).await;
                        h.answer_child_approval(ticket, a).await
                    }
                    None => {
                        let _ = a.reply.send(child_unavailable("the parent session ended"));
                    }
                }
            }
        });
        let weak = Arc::downgrade(self);
        tokio::task::spawn_local(async move {
            while let Some(ev) = rx.recv().await {
                let Some(h) = weak.upgrade() else { break };
                match ev {
                    child_events::ChildEvent::Start {
                        id,
                        agent_id,
                        name,
                        label,
                        run_id,
                        seq,
                        task,
                        parent_session,
                        child_session_id,
                    } => {
                        let (session, generation) = parent_session.unzip();
                        h.kernel
                            .emit_json(
                                "agent/child-start",
                                serde_json::json!({
                                    "id": id,
                                    "agent_id": agent_id,
                                    "name": name,
                                    "label": label,
                                    "run_id": run_id,
                                    "seq": seq,
                                    "task": task,
                                    "parent_session": session,
                                    "parent_generation": generation,
                                    "child_session_id": child_session_id,
                                }),
                            )
                            .await
                    }
                    child_events::ChildEvent::End {
                        id,
                        agent_id,
                        name,
                        label,
                        ok,
                        status,
                        run_id,
                        seq,
                        parent_session,
                        child_session_id,
                        text,
                        error,
                        usage,
                    } => {
                        let (session, generation) = parent_session.unzip();
                        h.kernel
                            .emit_json(
                                "agent/child-end",
                                serde_json::json!({
                                    "id": id,
                                    "agent_id": agent_id,
                                    "name": name,
                                    "label": label,
                                    "ok": ok,
                                    "status": status,
                                    "run_id": run_id,
                                    "seq": seq,
                                    "parent_session": session,
                                    "parent_generation": generation,
                                    "child_session_id": child_session_id,
                                    "text": text,
                                    "error": error,
                                    "usage": usage,
                                }),
                            )
                            .await
                    }
                    child_events::ChildEvent::RuleCheck(r) => {
                        tokio::task::spawn_local(async move {
                            let v = shared_rule::evaluate(&h, &r.call, &r.info).await;
                            let _ = r.reply.send(v.unwrap_or_default());
                        });
                    }
                    child_events::ChildEvent::Approval(a) => {
                        // announced before it can be dequeued: the answering side's removal is
                        // always the later event
                        let ticket = queue.push(&a.origin);
                        h.kernel.emit_json("agent/approval-queue", queue.event()).await;
                        if let Err(e) = atx.send((ticket, *a)) {
                            queue.remove(ticket);
                            let _ = e.0.1.reply.send(child_unavailable("the parent session ended"));
                        }
                    }
                }
            }
        });
    }

    /// A sub-agent's approval request (SPEC §5.9 part six), answered with the parent's own rules:
    /// its `tool/approval` listeners (RPC host, plugins) vote; without any, the interactive UI
    /// asks the user (the dialog names the sub-agent and its task); otherwise (headless) it is
    /// `unavailable`, i.e. denied. The call and info carry `origin`
    /// (`{agent_id, id, label?, task?, run_id?, phase?}`); `agent/child-approval` announces the
    /// request and the parent's `tool/approval-result` reports the outcome (with `call.origin`),
    /// so `/permission log`, status integrations and headless exit codes see it like the
    /// parent's own approvals. Ported from Claude Code (sub-agent prompts in the main session,
    /// labelled with the agent) and Kimi CLI (`subagents/runner.py`: the root approval runtime
    /// answers a subagent's requests, tagged with its source).
    async fn answer_child_approval(self: &Arc<Self>, ticket: u64, a: child_events::ChildApproval) {
        let child_events::ChildApproval { origin, mut call, mut info, verdict, shares_rules, mut reply } = a;
        if reply.is_closed() {
            return; // the child stopped (cancelled) while queued
        }
        for v in [&mut call, &mut info] {
            if !v.is_object() {
                *v = serde_json::json!({});
            }
            v["origin"] = origin.clone();
        }
        let args = call.get("arguments").cloned().unwrap_or_default();
        let s = |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
        self.kernel
            .emit_json(
                "agent/child-approval",
                serde_json::json!({
                    "origin": origin,
                    "request_id": ticket,
                    "tool": call.get("name"),
                    "command": s(&args, "command"),
                    "path": s(&args, "path"),
                    "reason": verdict.get("reason"),
                }),
            )
            .await;
        // a rule saved since the child asked (or one only the parent has) decides it like a fresh
        // call; otherwise the parent's approval path answers (see shared_rule.rs)
        let decision = async {
            if self.service_table("approvals").is_some() {
                return self
                    .review_child_approval(shares_rules, &call, &info, &verdict)
                    .await
                    .unwrap_or_else(|e| (serde_json::json!({"decision":"deny","reason":e.to_string()}), "error"));
            }
            let resolved = shared_rule::resolve_request(self, shares_rules, &call, &info).await;
            match resolved {
                Some(v) => (v, "rule"),
                None => self.decide_child_approval(&call, &info, &verdict).await.unwrap_or_else(|e| {
                    (
                        serde_json::json!({ "decision": "deny", "reason": format!("sub-agent approval failed: {e}") }),
                        "error",
                    )
                }),
            }
        };
        let (mut vote, source) = tokio::select! {
            biased;
            _ = reply.closed() => (serde_json::json!({ "decision": "deny", "reason": "sub-agent cancelled" }), "cancelled"),
            decision = decision => if reply.is_closed() {
                (serde_json::json!({ "decision": "deny", "reason": "sub-agent cancelled" }), "cancelled")
            } else { decision },
        };
        // Rules may have changed while the parent dialog was open. A newly observed deny
        // still wins, regardless of the reason for the original approval.
        if vote.get("decision").and_then(|d| d.as_str()) == Some("allow")
            && let Some(deny) = shared_rule::resolve_request(self, shares_rules, &call, &info).await
            && deny.get("decision").and_then(|d| d.as_str()) == Some("deny")
        {
            vote = deny;
        }
        // "remember": the rule the dialog showed, handed to the persisting side (proposed_rule.rs)
        let rule_token = vote.get("amendment").map(|r| proposed_rule::approve(self.lua(), r));
        let decision = match (s(&vote, "decision").as_deref(), vote.get("unavailable"), vote.get("abort")) {
            (Some("allow"), _, _) => s(&vote, "grant").unwrap_or_else(|| "allow".into()),
            (_, Some(serde_json::Value::Bool(true)), _) => "unavailable".into(),
            (_, _, Some(serde_json::Value::Bool(true))) => "abort".into(),
            _ => "deny".into(),
        };
        self.kernel
            .emit_json(
                "tool/approval-result",
                serde_json::json!({
                    "call": call,
                    "info": info,
                    "child_approval_id": ticket,
                    "decision": decision,
                    "amendment": vote.get("amendment"),
                    "permission_constraints": vote.get("permission_constraints"),
                    "scope": vote.get("scope"),
                    "rule_token": rule_token,
                    "source": source,
                    "reason": vote.get("reason"),
                    "origin": origin,
                }),
            )
            .await;
        let _ = reply.send(vote);
    }

    async fn review_child_approval(
        self: &Arc<Self>,
        shares_rules: bool,
        call: &serde_json::Value,
        info: &serde_json::Value,
        verdict: &serde_json::Value,
    ) -> mlua::Result<(serde_json::Value, &'static str)> {
        let lua = self.lua();
        let host = self.clone();
        let (c, i, v) = (call.clone(), info.clone(), verdict.clone());
        let answer = lua.create_async_function(move |lua, ()| {
            let host = host.clone();
            let (c, i, v) = (c.clone(), i.clone(), v.clone());
            async move {
                let (mut vote, source) = match shared_rule::resolve_request(&host, shares_rules, &c, &i).await {
                    Some(vote) => (vote, "rule"),
                    None => host.decide_child_approval(&c, &i, &v).await?,
                };
                // The shared gate preserves the answerer's provenance unless it replaces
                // that answer with a policy, cancellation or reviewer decision.
                vote["source"] = source.into();
                mare_shared::lua::json_to_lua(&lua, &vote)
            }
        })?;
        let history = self
            .call_service("agent", "messages", MultiValue::new())
            .await
            .ok()
            .and_then(|values| values.into_iter().next())
            .map(|value| {
                // Strict and bounded while walking the Lua value: an oversized history or a
                // non-JSON field fails this review (deny) instead of allocating or dropping.
                mare_shared::lua::strict_lua_to_json_bounded(lua, value, mare_shared::lua::HISTORY_LOSSLESS_MAX_NODES)
            })
            .transpose()?
            .unwrap_or_default();
        let action = lua.create_table()?;
        action.set("call", mare_shared::lua::json_to_lua_lossless(lua, call)?)?;
        action.set("info", mare_shared::lua::json_to_lua_lossless(lua, info)?)?;
        action.set("verdict", mare_shared::lua::json_to_lua_lossless(lua, verdict)?)?;
        if let Some(schema) = call.get("schema") {
            action.set("schema", mare_shared::lua::json_to_lua_lossless(lua, schema)?)?;
        }
        action.set(
            "history",
            mare_shared::lua::json_to_lua_lossless_bounded(
                lua,
                &history,
                mare_shared::lua::HISTORY_LOSSLESS_MAX_NODES,
            )?,
        )?;
        let service =
            self.service_table("approvals").ok_or_else(|| mlua::Error::runtime("approval service disappeared"))?;
        let request: mlua::Function = service.get("request")?;
        let result: Value = request.call_async((service, self.root.clone(), "tool", action, answer)).await?;
        let mut vote = mare_shared::lua::lua_to_json(lua, result)?;
        if vote["decision"] == "unavailable" {
            vote["decision"] = "deny".into();
            vote["unavailable"] = true.into();
        }
        let source = match vote["source"].as_str() {
            Some("rule") => "rule",
            Some("user") => "user",
            Some("policy") => "policy",
            Some("none") => "none",
            Some("error") => "error",
            Some("reviewer") => "reviewer",
            Some("cancelled") => "cancelled",
            _ => "approval-policy",
        };
        if let Some(object) = vote.as_object_mut() {
            object.remove("source");
            object.remove("outcome");
        }
        Ok((vote, source))
    }

    /// -> (policy vote for the child, who answered: "policy" | "user" | "none")
    async fn decide_child_approval(
        self: &Arc<Self>,
        call: &serde_json::Value,
        info: &serde_json::Value,
        verdict: &serde_json::Value,
    ) -> mlua::Result<(serde_json::Value, &'static str)> {
        let lua = self.lua();
        let j = |v: &serde_json::Value| mare_shared::lua::json_to_lua_lossless(lua, v);
        if self.kernel.listener_count("tool/approval") > 0 {
            let v = self
                .kernel
                .policy_with(
                    "tool/approval",
                    MultiValue::from_vec(vec![j(call)?, j(info)?, j(verdict)?]),
                    mare_kernel::PolicyOptions { require_explicit_approval: true },
                )
                .await?;
            let mut out = serde_json::json!({ "decision": v.get::<String>("decision")? });
            if out["decision"] == "ask" {
                // nobody decided: not an approval
                out = serde_json::json!({ "decision": "deny", "reason": "nobody approved the request" });
            }
            for k in ["grant", "reason", "scope"] {
                if let Some(x) = v.get::<Option<String>>(k)? {
                    out[k] = x.into();
                }
            }
            for k in ["abort", "unavailable"] {
                if v.get::<Option<bool>>(k)?.unwrap_or(false) {
                    out[k] = true.into();
                }
            }
            if let Value::Table(constraints) = v.get::<Value>("permission_constraints")? {
                // Child policy votes accept one profile; retain all constraints by forwarding
                // their intersection in the child approval adapter below.
                out["permission_constraints"] = mare_shared::lua::lua_to_json(lua, Value::Table(constraints))?;
            }
            if let Value::Table(constraints) = v.get::<Value>("sandboxes")? {
                out["sandbox_constraints"] = mare_shared::lua::lua_to_json(lua, Value::Table(constraints))?;
            }
            // a remembered rule is the one proposed to (and shown by) the listener, never another
            if out["decision"] == "allow"
                && let Value::Table(a) = v.get::<Value>("amendment")?
                && let Some(proposed) = proposed_rule::snapshot(verdict)
                && proposed_rule::is(&proposed, &mare_shared::lua::lua_to_json(lua, Value::Table(a))?)
            {
                out["amendment"] = proposed;
            }
            return Ok((out, "policy"));
        }
        let connected: bool = lua.load("return mare.ui.connected()").set_name("=child_approval").eval()?;
        if !connected {
            // SPEC §3.2: nobody can answer → `unavailable` (a recorded deny), same as the parent
            return Ok((child_unavailable("approval required but nobody can answer (headless)"), "none"));
        }
        // the proposed rule, fixed now: the dialog gets a copy to show and "remember" keeps this
        let proposed = proposed_rule::snapshot(verdict);
        let mut shown = verdict.clone();
        if let Some(v) = shown.as_object_mut() {
            v.remove("amendment"); // the child's own text never reaches the dialog
        }
        let ev = serde_json::json!({ "call": call, "info": info, "verdict": shown, "rule": proposed });
        // one dialog at a time: wait for open dialogs to close; if ours is replaced by another
        // one (it ends without an answer while another started), ask again afterwards
        for _ in 0..10 {
            self.waits.until_idle().await;
            let before = self.waits.started.get();
            // the presentation plugin (agent-approvals) answers; nobody, an error or anything
            // outside the closed set of choices is `unavailable`, never an approval
            let Some(answer) = self.kernel.bail_json("agent/approval-dialog", ev.clone()).await else {
                return Ok((child_unavailable(NO_DIALOG), "none"));
            };
            let Ok(choice) = dialog_choice(&answer, proposed.is_some()) else {
                return Ok((child_unavailable(INVALID_ANSWER), "error"));
            };
            if choice.is_none() && self.waits.started.get() > before + 1 {
                continue; // replaced by another dialog, not answered
            }
            let vote = match choice {
                Some(d @ ("allow" | "allow_session" | "allow_amend")) => {
                    let mut v = serde_json::json!({ "decision": "allow", "grant": d });
                    // "remember" keeps the host's snapshot, whatever the answer carries
                    if d == "allow_amend"
                        && let Some(a) = &proposed
                    {
                        v["amendment"] = a.clone();
                    }
                    v
                }
                Some("abort") => {
                    serde_json::json!({ "decision": "deny", "abort": true, "reason": "declined by the user" })
                }
                _ => {
                    // an explicit Deny may say why (the child's model reads it); dismissed: no reason
                    let why = answer.get("reason").and_then(|r| r.as_str()).filter(|_| choice.is_some());
                    let reason = match why {
                        Some(w) => format!("declined by the user: {w}"),
                        None => "declined by the user".to_string(),
                    };
                    serde_json::json!({ "decision": "deny", "reason": reason })
                }
            };
            return Ok((vote, "user"));
        }
        Ok((serde_json::json!({ "decision": "deny", "reason": "the approval dialog kept being replaced" }), "user"))
    }
}

/// The vote a child gets when nobody can answer (SPEC §3.2: a recorded deny).
fn child_unavailable(reason: &str) -> serde_json::Value {
    serde_json::json!({ "decision": "deny", "unavailable": true, "reason": reason })
}

const NO_DIALOG: &str = "approval required but no approval dialog answered (agent-approvals is off or failed)";
const INVALID_ANSWER: &str = "approval required but the approval dialog returned an invalid answer";

/// The dialog's answer `{choice?, reason?}` → its choice (`None`: dismissed without one), or
/// `Err` for anything else: not a table, a choice outside the set, "remember" with no rule shown.
fn dialog_choice(answer: &serde_json::Value, has_rule: bool) -> Result<Option<&'static str>, ()> {
    let fields = match answer {
        serde_json::Value::Object(o) => o,
        serde_json::Value::Array(a) if a.is_empty() => return Ok(None), // `{}` from Lua
        _ => return Err(()),
    };
    let choice = match fields.get("choice") {
        None | Some(serde_json::Value::Null) => return Ok(None),
        Some(c) => c.as_str().ok_or(())?,
    };
    ["allow", "allow_session", "allow_amend", "deny", "abort"]
        .into_iter()
        .find(|c| *c == choice && (*c != "allow_amend" || has_rule))
        .map(Some)
        .ok_or(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn parent_child_approval_and_shared_rule_preserve_json_null_fields() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = std::env::temp_dir().join(format!("mare-child-null-test-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                let host = Host::new(crate::HostOptions {
                    cwd: dir.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({"model":"faux/echo","plugins":{"permissions":{"enabled":false}}}),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({"no_session":true}),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
                let lua = host.lua();
                let ctx = mare_kernel::root_ctx(&host.kernel).unwrap();
                lua.globals().set("child_null_ctx", ctx).unwrap();
                lua.load(
                    r#"
                    child_null_ctx:on("tool/approval", function(call)
                        if call and call.arguments and call.arguments.mode == mare.json.null then
                            return { decision = "allow" }
                        end
                        return { decision = "deny", reason = "mode=null was dropped" }
                    end)
                    child_null_ctx:provide("permissions", {
                        preset = function() return "ask" end,
                        presets = function() return {} end,
                        set = function() end,
                        rules = function() return {} end,
                        check = function() return {} end,
                        describe = function() return {} end,
                        add_rules = function() end,
                        request = function() return {} end,
                        grants = function() return {} end,
                        describe_request = function() return {} end,
                        resolve_request = function() return {} end,
                        commit_request = function() end,
                        policy_revision = function() return 0 end,
                        is_partial = function() return false end,
                        rule_verdict = function(_, _, call)
                            if call and call.arguments and call.arguments.mode == mare.json.null then
                                return { decision = "allow" }
                            end
                            return { decision = "deny", reason = "mode=null was dropped in rule_verdict" }
                        end,
                    })
                    "#,
                )
                .exec()
                .unwrap();

                let call = serde_json::json!({"id":"c1","name":"bash","arguments":{"mode":null}});
                let info = serde_json::json!({});
                let verdict = serde_json::json!({"decision":"ask"});

                let (vote, _) = host.decide_child_approval(&call, &info, &verdict).await.unwrap();
                assert_eq!(vote["decision"], "allow", "decide_child_approval dropped null: {vote}");

                let rule = shared_rule::evaluate(&host, &call, &info).await.unwrap();
                assert_eq!(rule["decision"], "allow", "shared_rule::evaluate dropped null: {rule}");

                host.shutdown().await;
                let _ = std::fs::remove_dir_all(&dir);
            })
            .await;
    }

    #[tokio::test]
    async fn review_child_approval_handles_history_exceeding_10k_nodes() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = std::env::temp_dir().join(format!("mare-child-history-test-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                let host = Host::new(crate::HostOptions {
                    cwd: dir.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({
                        "model": "faux/echo",
                        "plugins": {
                            "permissions": { "enabled": false },
                            "approvals": { "reviewer": "fixture" }
                        }
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({"no_session":true}),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
                let lua = host.lua();
                let ctx = mare_kernel::root_ctx(&host.kernel).unwrap();
                lua.globals().set("child_hist_ctx", ctx).unwrap();
                lua.load(
                    r#"
                    -- > 10,000 JSON nodes (2,500 messages * ~7 nodes = ~17,500 nodes)
                    local msgs = {}
                    for i = 1, 2500 do
                        msgs[i] = { role = "user", content = { { type = "text", text = "msg " .. i } } }
                    end
                    local agent = assert(child_hist_ctx:inject("agent"))
                    agent:set_messages(msgs, { notify = false })
                    local approvals = assert(child_hist_ctx:inject("approvals"))
                    approvals:register_reviewer("fixture", function(action)
                        assert(#action.history == 2500, "expected 2500 history entries, got " .. tostring(#action.history))
                        return { decision = "allow" }
                    end)
                    "#,
                )
                .exec()
                .unwrap();

                let call = serde_json::json!({"id":"c1","name":"bash","arguments":{"command":"echo hi"}});
                let info = serde_json::json!({});
                let verdict = serde_json::json!({"decision":"ask"});

                let (vote, source) = host.review_child_approval(false, &call, &info, &verdict).await.unwrap();
                assert_eq!(vote["decision"], "allow", "unexpected vote: {vote}");
                assert_eq!(source, "reviewer");

                host.shutdown().await;
                let _ = std::fs::remove_dir_all(&dir);
            })
            .await;
    }

    /// History beyond the lossless node budget, or carrying a non-JSON field, fails the review
    /// (the caller turns it into a deny) before the reviewer sees a partial or lossy copy.
    #[tokio::test]
    async fn review_child_approval_rejects_over_budget_or_non_json_history() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = std::env::temp_dir().join(format!("mare-child-history-budget-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                let host = Host::new(crate::HostOptions {
                    cwd: dir.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({
                        "model": "faux/echo",
                        "plugins": {
                            "permissions": { "enabled": false },
                            "approvals": { "reviewer": "fixture" }
                        }
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({"no_session":true}),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
                let lua = host.lua();
                let ctx = mare_kernel::root_ctx(&host.kernel).unwrap();
                lua.globals().set("child_budget_ctx", ctx).unwrap();
                lua.globals().set("MAX_NODES", mare_shared::lua::HISTORY_LOSSLESS_MAX_NODES).unwrap();
                lua.load(
                    r#"
                    REVIEWED = 0
                    local approvals = assert(child_budget_ctx:inject("approvals"))
                    approvals:register_reviewer("fixture", function()
                        REVIEWED = REVIEWED + 1
                        return { decision = "allow" }
                    end)
                    function SET_HISTORY(kind)
                        local agent = assert(child_budget_ctx:inject("agent"))
                        if kind == "big" then
                            -- each text part is 3 nodes: just over the budget in one message
                            local parts = {}
                            for i = 1, MAX_NODES // 3 + 1 do
                                parts[i] = { type = "text", text = "x" }
                            end
                            agent:set_messages({ { role = "user", content = parts } }, { notify = false })
                        else
                            agent:set_messages({ { role = "user", content = { { type = "text", text = "hi" } },
                                extra = function() end } }, { notify = false })
                        end
                    end
                    "#,
                )
                .exec()
                .unwrap();

                let call = serde_json::json!({"id":"c1","name":"bash","arguments":{"command":"echo hi"}});
                let info = serde_json::json!({});
                let verdict = serde_json::json!({"decision":"ask"});
                for kind in ["big", "function"] {
                    lua.load(format!("SET_HISTORY('{kind}')")).exec_async().await.unwrap();
                    let error =
                        host.review_child_approval(false, &call, &info, &verdict).await.unwrap_err().to_string();
                    let expected = if kind == "big" { "exceeds resource limit" } else { "unsupported JSON value" };
                    assert!(error.contains(expected), "{kind}: {error}");
                }
                assert_eq!(lua.load("return REVIEWED").eval::<i64>().unwrap(), 0);

                host.shutdown().await;
                let _ = std::fs::remove_dir_all(&dir);
            })
            .await;
    }

    /// LZ55 on the child-approval path: integers and decimals in the projected history and in the
    /// child's call reach the reviewer exactly; a call number Lua cannot hold fails the review
    /// (deny) instead of being rounded or exposed as serde_json's private number map.
    #[tokio::test]
    async fn review_child_approval_numbers_are_exact_or_refused() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = std::env::temp_dir().join(format!("mare-child-numbers-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                let host = Host::new(crate::HostOptions {
                    cwd: dir.clone(),
                    mode: mare_plugin::Mode::Print,
                    config: serde_json::json!({
                        "model": "faux/echo",
                        "plugins": {
                            "permissions": { "enabled": false },
                            "approvals": { "reviewer": "fixture" }
                        }
                    }),
                    load_init: false,
                    project_trusted: false,
                    args: serde_json::json!({"no_session":true}),
                    no_user_plugins: true,
                })
                .await
                .unwrap();
                let lua = host.lua();
                lua.globals().set("child_num_ctx", mare_kernel::root_ctx(&host.kernel).unwrap()).unwrap();
                lua.load(
                    r#"
                    REVIEWED = 0
                    local function show(n)
                        if type(n) ~= "number" then return type(n) end
                        return math.type(n) .. ":" .. (math.type(n) == "integer" and tostring(n) or ("%.17g"):format(n))
                    end
                    local approvals = assert(child_num_ctx:inject("approvals"))
                    approvals:register_reviewer("fixture", function(action)
                        REVIEWED = REVIEWED + 1
                        local meta = action.history[1].meta
                        SEEN = {
                            hist_int = show(meta.i), hist_neg = show(meta.neg), hist_dec = show(meta.f),
                            call = show(action.call.arguments.n),
                        }
                        return { decision = "allow" }
                    end)
                    local agent = assert(child_num_ctx:inject("agent"))
                    agent:set_messages({ { role = "user", content = { { type = "text", text = "hi" } },
                        meta = { i = 9007199254740993, neg = -42, f = 0.1 } } }, { notify = false })
                    "#,
                )
                .exec_async()
                .await
                .unwrap();

                let info = serde_json::json!({});
                let verdict = serde_json::json!({"decision":"ask"});
                let call_with = |raw: &str| -> serde_json::Value {
                    let n: serde_json::Value = serde_json::from_str(raw).unwrap();
                    assert_eq!(n.to_string(), raw, "the call must carry the exact number text");
                    serde_json::json!({"id":"c1","name":"bash","arguments":{"command":"echo hi","n":n}})
                };

                for (raw, want) in [("9007199254740993", "integer:9007199254740993"), ("0.1", "float:0.1")] {
                    let (vote, _) = host.review_child_approval(false, &call_with(raw), &info, &verdict).await.unwrap();
                    assert_eq!(vote["decision"], "allow", "{raw}: {vote}");
                    let seen: std::collections::HashMap<String, String> = lua.load("return SEEN").eval().unwrap();
                    assert_eq!(seen["hist_int"], "integer:9007199254740993", "{seen:?}");
                    assert_eq!(seen["hist_neg"], "integer:-42", "{seen:?}");
                    let float = |s: &str| s.strip_prefix("float:").map(|v| v.parse::<f64>().unwrap());
                    assert_eq!(float(&seen["hist_dec"]), Some(0.1), "{seen:?}");
                    match float(want) {
                        Some(f) => assert_eq!(float(&seen["call"]), Some(f), "{raw}: {seen:?}"),
                        None => assert_eq!(seen["call"], want, "{raw}: {seen:?}"),
                    }
                }
                let reviewed_ok = lua.load("return REVIEWED").eval::<i64>().unwrap();
                assert_eq!(reviewed_ok, 2);

                for raw in ["1.00000000000000001", "18446744073709551616"] {
                    let error = host
                        .review_child_approval(false, &call_with(raw), &info, &verdict)
                        .await
                        .unwrap_err()
                        .to_string();
                    assert!(error.contains("cannot be represented losslessly"), "{raw}: {error}");
                    assert!(!error.contains("$serde_json"), "{raw}: private number map leaked: {error}");
                }
                assert_eq!(
                    lua.load("return REVIEWED").eval::<i64>().unwrap(),
                    reviewed_ok,
                    "refused calls reach no reviewer"
                );

                host.shutdown().await;
                let _ = std::fs::remove_dir_all(&dir);
            })
            .await;
    }
}
