//! Sub-agent events in the parent: child lifecycle events, and a child's approvals answered by
//! the parent's dialog one at a time.

use std::sync::Arc;

use mlua::{Function, MultiValue, Value};

use crate::Host;
use crate::approvals::{approval_queue, child_events, proposed_rule, shared_rule};

impl Host {
    /// Network approval (SPEC §5.9): a sandboxed process asking for a host outside the allow
    /// list becomes a `net/approval` policy vote (fail-closed; nobody listening = refused).
    /// `allow_session` / `allow_amend` are cached per session and host:port (Codex
    /// `HostApprovalKey`); every outcome is reported as `net/approval-result`.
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
                        h.answer_child_approval(a).await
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
                    child_events::ChildEvent::Start { id, label } => {
                        h.kernel.emit_json("agent/child-start", serde_json::json!({ "id": id, "label": label })).await
                    }
                    child_events::ChildEvent::End { id, ok } => {
                        h.kernel.emit_json("agent/child-end", serde_json::json!({ "id": id, "ok": ok })).await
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
    async fn answer_child_approval(self: &Arc<Self>, a: child_events::ChildApproval) {
        let child_events::ChildApproval { origin, mut call, mut info, verdict, shares_rules, reply } = a;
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
                    "tool": call.get("name"),
                    "command": s(&args, "command"),
                    "path": s(&args, "path"),
                    "reason": verdict.get("reason"),
                }),
            )
            .await;
        // a rule saved since the child asked (or one only the parent has) decides it like a fresh
        // call; otherwise the parent's approval path answers (see shared_rule.rs)
        let resolved = shared_rule::resolve_request(self, shares_rules, &call, &info).await;
        let (vote, source) = match resolved {
            Some(v) => (v, "rule"),
            None => self.decide_child_approval(&call, &info, &verdict).await.unwrap_or_else(|e| {
                (
                    serde_json::json!({ "decision": "deny", "reason": format!("sub-agent approval failed: {e}") }),
                    "error",
                )
            }),
        };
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
                    "decision": decision,
                    "amendment": vote.get("amendment"),
                    "rule_token": rule_token,
                    "source": source,
                    "reason": vote.get("reason"),
                    "origin": origin,
                }),
            )
            .await;
        let _ = reply.send(vote);
    }

    /// -> (policy vote for the child, who answered: "policy" | "user" | "none")
    async fn decide_child_approval(
        self: &Arc<Self>,
        call: &serde_json::Value,
        info: &serde_json::Value,
        verdict: &serde_json::Value,
    ) -> mlua::Result<(serde_json::Value, &'static str)> {
        let lua = self.lua();
        let j = |v: &serde_json::Value| mare_shared::lua::json_to_lua(lua, v);
        if self.kernel.listener_count("tool/approval") > 0 {
            let v = self
                .kernel
                .policy("tool/approval", MultiValue::from_vec(vec![j(call)?, j(info)?, j(verdict)?]))
                .await?;
            let mut out = serde_json::json!({ "decision": v.get::<String>("decision")? });
            if out["decision"] == "ask" {
                // nobody decided: not an approval
                out = serde_json::json!({ "decision": "deny", "reason": "nobody approved the request" });
            }
            for k in ["grant", "reason"] {
                if let Some(x) = v.get::<Option<String>>(k)? {
                    out[k] = x.into();
                }
            }
            for k in ["abort", "unavailable"] {
                if v.get::<Option<bool>>(k)?.unwrap_or(false) {
                    out[k] = true.into();
                }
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
        let dialog: Function = lua.load(CHILD_APPROVAL_DIALOG).set_name("=child_approval").eval()?;
        // the proposed rule, fixed now: the dialog shows this object and "remember" keeps it
        let proposed = proposed_rule::snapshot(verdict);
        let rule_text = proposed.as_ref().map(proposed_rule::describe);
        // one dialog at a time: wait for open dialogs to close; if ours is replaced by another
        // one (it ends without an answer while another started), ask again afterwards
        for _ in 0..10 {
            self.waits.until_idle().await;
            let before = self.waits.started.get();
            // (choice, key, the reason typed after an explicit deny)
            let (choice, key, why): (Option<String>, Option<String>, Option<String>) =
                dialog.call_async((j(call)?, j(info)?, j(verdict)?, rule_text.clone())).await?;
            let replaced = choice.is_none() && self.waits.started.get() > before + 1;
            if replaced {
                continue;
            }
            let d = if key.as_deref() == Some("ctrl+c") {
                "abort".to_string()
            } else {
                choice.unwrap_or_else(|| "deny".into())
            };
            let vote = match d.as_str() {
                "allow" | "allow_session" | "allow_amend" => {
                    let mut v = serde_json::json!({ "decision": "allow", "grant": d });
                    if d == "allow_amend"
                        && let Some(a) = &proposed
                    {
                        v["amendment"] = a.clone();
                    }
                    v
                }
                "abort" => serde_json::json!({ "decision": "deny", "abort": true, "reason": "declined by the user" }),
                _ => {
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

/// The parent's dialog for a sub-agent's approval: the same choices as the tools service's own
/// dialog, titled with the sub-agent and its task. Returns (choice | nil, key, reason | nil): an
/// explicit Deny asks why, and the reason reaches the child's tool result.
const CHILD_APPROVAL_DIALOG: &str = r#"
return function(call, info, verdict, rule)
    local o = call.origin or {}
    -- the source agent (Codex names the thread an approval comes from): label, the run it
    -- belongs to (a workflow's run / phase) and its task
    local who = tostring(o.label or o.agent_id or "sub-agent")
    if o.run_id then
        who = who .. " · run " .. tostring(o.run_id)
    end
    if o.phase then
        who = who .. " · " .. tostring(o.phase)
    end
    if o.task then
        who = who .. " · " .. tostring(o.task)
    end
    local a = call.arguments or {}
    local what = a.command or a.path
    what = what and (": " .. tostring(what)) or ""
    if #what > 120 then
        what = what:sub(1, 119) .. "…"
    end
    local items = { "Allow once (y)", "Allow for this session (a)" }
    local choices = { "allow", "allow_session" }
    local keys = {
        { key = "ctrl+c", label = "deny and stop" },
        { key = "y", label = "allow once" },
        { key = "a", label = "this session" },
    }
    local by_key = { y = "allow", a = "allow_session", n = "deny" }
    -- the proposed rule as its own fields say (the host renders it; never the child's description)
    if rule then
        items[#items + 1] = "Allow and remember (A): " .. rule
        choices[#choices + 1] = "allow_amend"
        keys[#keys + 1] = { key = "A", label = "remember" }
        by_key.A = "allow_amend"
    end
    keys[#keys + 1] = { key = "n", label = "deny" }
    items[#items + 1] = "Deny, and tell the sub-agent why (n)"
    choices[#choices + 1] = "deny"
    items[#items + 1] = "Deny and stop the sub-agent's turn (ctrl+c)"
    choices[#choices + 1] = "abort"
    -- an explicit Deny (not Esc, not Ctrl+C) asks why, as the main approval box does: the child's
    -- model reads it in the tool result; Enter on an empty line or Esc skips it
    local function why()
        local w = mare.ui.input({
            title = "Tell the sub-agent why (optional — Enter to skip)",
            placeholder = "e.g. use the staging database instead",
        })
        w = type(w) == "string" and mare.text.sanitize(w):match("^%s*(.-)%s*$") or ""
        return w ~= "" and w or nil
    end
    local i, _, key = mare.ui.select({
        wait_kind = "approval",
        origin = o,
        title = ("[%s] Allow %s%s%s?%s"):format(
            who,
            tostring(call.name),
            what,
            (info and info.unconfined) and " (runs outside the local sandbox)" or "",
            (verdict and verdict.reason) and ("  " .. tostring(verdict.reason)) or ""
        ),
        items = items,
        keys = keys,
    })
    local choice
    if key and by_key[key] then
        choice, key = by_key[key], nil
    else
        choice = i and choices[i] or nil
    end
    if choice == "deny" and key ~= "ctrl+c" then
        return choice, key, why()
    end
    return choice, key, nil
end
"#;
