//! Fail-closed policy dispatch and strict vote validation (SPEC §3.2).

use std::collections::{HashMap, HashSet};

use mlua::{MultiValue, Table, Value};

use crate::Kernel;
use crate::dispatch::events::record_event;

impl Kernel {
    /// Listener ids that lose their decision slot to an earlier registered listener.
    fn slot_losers(&self, event: &str) -> HashSet<u64> {
        let st = self.st();
        let mut first: HashMap<&str, u64> = HashMap::new();
        let Some(v) = st.listeners.get(event) else { return HashSet::new() };
        for l in v {
            if let Some(s) = &l.slot {
                let e = first.entry(s.as_str()).or_insert(l.id);
                *e = (*e).min(l.id);
            }
        }
        v.iter().filter(|l| l.slot.as_deref().is_some_and(|s| first[s] != l.id)).map(|l| l.id).collect()
    }

    /// Security dispatch (SPEC §3.2 `policy`, §3.6 part three). Rules (oh-my-pi `runner.ts`,
    /// Codex `permission_request.rs`, pi `tool_call`):
    /// * listeners run in order (priority, then registration); the **first `deny` stops** the
    ///   dispatch and is final; otherwise the result folds `ask` > `allow`;
    /// * an error, timeout (`on(..., {timeout_ms})`), cancellation or invalid vote is a `deny`;
    /// * a vote is `nil` (no objection), `"allow"`, `"deny"`, `"ask"`, or a table with exactly
    ///   these fields ([`parse_vote`], Cursor-style strict validation — unknown decisions or
    ///   fields make the vote invalid): `decision` (required) · `reason` · `grant` (with allow:
    ///   `"allow"|"allow_session"|"allow_amend"`, SPEC §3.6 approval decisions) · `abort` (with
    ///   deny: end the turn) · `unavailable` (with deny: nobody could answer) · `amendment` ·
    ///   `sandbox` (a restriction), `sandbox_constraints` (additional restrictions) and
    ///   `sandbox_grant` (one explicit tool/before escalation candidate). Votes never rewrite: arguments are frozen before voting (an `arguments`
    ///   field is an invalid vote, i.e. deny) — rewriting happens earlier in [`Kernel::rewrite`];
    /// * `net/approval` additionally requires an explicit `allow` vote: no listeners or only
    ///   `nil` votes produce an unavailable denial; an `ask` never grants access;
    /// * stateful checks occupy one decision slot (`{slot = name}`): only the first registered
    ///   listener of a slot runs (dsh `fs-observation-policy`).
    ///
    /// Returns `{decision, reason?, reasons, grant?, abort?, unavailable?, amendment?, sandboxes,
    /// sandbox_grant?, sandbox?, block?}` (`block` = the deny reason, for older callers).
    pub async fn policy(&self, event: &str, args: MultiValue) -> mlua::Result<Table> {
        record_event(event);
        // a security vote is never dropped from a tap: the producer waits for room
        self.tap_wait(event, &args).await;
        let lua = self.lua().clone();
        let args: Vec<Value> = args.into_vec();
        let mut decision = "allow";
        let mut explicitly_approved = false;
        let mut reason: Option<String> = None;
        let grank = |g: &str| match g {
            "allow_amend" => 2,
            "allow_session" => 1,
            _ => 0,
        };
        let mut grant = "allow";
        let mut abort = false;
        let mut unavailable = false;
        let mut amendment = Value::Nil;
        // an `ask` vote may propose an amendment (a rule the approval dialog can offer to keep)
        let mut ask_amendment = Value::Nil;
        let mut ask_reasons = Vec::new();
        let mut categories: Vec<String> = Vec::new();
        // Every sandbox vote is a restriction; an explicit grant is a separate baseline.
        let sandboxes = lua.create_table()?;
        let mut sandbox_grant: Option<Value> = None;
        let mut permission_constraints = Vec::new();
        let mut permission_scope = None;
        let mut permission_once = false;
        let reasons = lua.create_table()?;
        let losers = self.slot_losers(event);
        for (id, f, plugin) in self.listeners(event) {
            if losers.contains(&id) || !self.alive(event, id) {
                continue;
            }
            let f = self.policy_function(event, id, f);
            self.consume(event, id);
            let span = self.begin_hook(event, &plugin, "policy").await;
            let call = f.call_async::<Value>(MultiValue::from_vec(args.clone()));
            let mut timed_out = false;
            let checked = async {
                match self.listener_timeout(event, id) {
                    Some(d) => match tokio::time::timeout(d, call).await {
                        Ok(r) => r,
                        Err(_) => {
                            timed_out = true;
                            Err(mlua::Error::runtime(format!("timed out after {}ms", d.as_millis())))
                        }
                    },
                    None => call.await,
                }
            };
            let (r, busy) = crate::dispatch::timing::timed(checked).await;
            self.record_slow_callback(event, &plugin, busy);
            let vote = match r {
                Ok(v) => {
                    let vote = parse_vote(&v)
                        .unwrap_or_else(|why| Vote::deny(format!("invalid policy result from {plugin}: {why}")));
                    explicitly_approved |= !v.is_nil() && vote.decision == "allow";
                    let status = if vote.decision == "deny" { "denied" } else { "completed" };
                    let err = if vote.decision == "deny" { vote.reason.as_deref() } else { None };
                    self.finish_hook(span, status, err).await;
                    vote
                }
                Err(e) => {
                    self.report(event, &plugin, &e);
                    let msg = format!("policy check by {plugin} failed: {e}");
                    self.finish_hook(span, if timed_out { "timeout" } else { "error" }, Some(&msg)).await;
                    Vote::deny(msg)
                }
            };
            if vote.decision != "allow" || vote.reason.is_some() {
                let e = lua.create_table()?;
                e.set("plugin", plugin.clone())?;
                e.set("decision", vote.decision)?;
                e.set("reason", vote.reason.clone())?;
                // Preserve each proposal, even when an earlier ask owns the dialog's single
                // amendment. Security consumers must not infer a proposal from display text.
                e.set("amendment", vote.amendment.clone())?;
                reasons.push(e)?;
            }
            if vote.decision == "deny" {
                // the first deny is final: later listeners can't turn it into an allow
                decision = "deny";
                reason = vote.reason;
                abort = vote.abort;
                unavailable = vote.unavailable;
                break;
            }
            let freeze = |value: Value| -> mlua::Result<Value> {
                match value {
                    Value::Table(_) => {
                        let json = mare_shared::lua::lua_to_json(&lua, value)?;
                        mare_shared::lua::json_to_lua(&lua, &json)
                    }
                    other => Ok(other),
                }
            };
            permission_once |= (vote.permissions.is_some() || !vote.permission_constraints.is_empty())
                && vote.scope.is_none()
                && vote.grant == "allow";
            if !vote.permission_constraints.is_empty() && event != "tool/approval" {
                decision = "deny";
                reason = Some("permission_constraints is only allowed in tool/approval votes".into());
                break;
            }
            for profile in vote.permission_constraints {
                permission_constraints.push(freeze(profile)?);
            }
            if let Some(profile) = vote.permissions {
                if event != "tool/approval" {
                    decision = "deny";
                    reason = Some("permissions is only allowed in tool/approval votes".into());
                    break;
                }
                permission_constraints.push(freeze(profile)?);
            }
            if let Some(scope) = vote.scope {
                if event != "tool/approval" {
                    decision = "deny";
                    reason = Some("scope is only allowed in tool/approval votes".into());
                    break;
                }
                if permission_scope != Some("turn") {
                    permission_scope = Some(scope);
                }
            }
            if let Some(sb) = vote.sandbox {
                sandboxes.push(freeze(sb)?)?;
            }
            for sb in vote.sandbox_constraints {
                sandboxes.push(freeze(sb)?)?;
            }
            if let Some(sb) = vote.sandbox_grant {
                if event != "tool/before" {
                    decision = "deny";
                    reason = Some("sandbox_grant is only allowed in tool/before votes".into());
                    break;
                }
                if sandbox_grant.is_some() {
                    decision = "deny";
                    reason = Some("conflicting policy sandbox grants".into());
                    break;
                }
                sandbox_grant = Some(freeze(sb)?);
            }
            if (event == "tool/before" || event == "permission/verdict") && vote.decision == "ask" {
                ask_reasons.push(vote.reason.clone().unwrap_or_else(|| format!("{plugin} requires approval")));
            }
            match vote.decision {
                "ask" => {
                    let mut required = vote.categories.clone();
                    if let Some(category) = &vote.category {
                        required.push(category.clone());
                    }
                    if required.is_empty() {
                        required.push("tool".into());
                    }
                    for category in required {
                        if !categories.contains(&category) {
                            categories.push(category);
                        }
                    }
                    if decision == "allow" {
                        decision = "ask";
                        reason = vote.reason;
                    } else if reason.is_none() {
                        reason = vote.reason;
                    }
                    if ask_amendment.is_nil()
                        && let Some(a) = vote.amendment
                    {
                        ask_amendment = a;
                    }
                }
                _ => {
                    if grank(vote.grant) > grank(grant) {
                        grant = vote.grant;
                        if let Some(a) = vote.amendment {
                            amendment = a;
                        }
                    }
                    if decision == "allow" && reason.is_none() {
                        reason = vote.reason;
                    }
                }
            }
        }
        // Approval is an affirmative grant, unlike ordinary policy's lack of objection.
        // Empty dispatches and abstaining observers must never authorize network access.
        if (event == "net/approval" || event == "tool/approval") && decision == "allow" && !explicitly_approved {
            decision = "deny";
            reason = Some("access requires explicit approval".into());
            unavailable = true;
        }
        if decision == "ask" && event == "permission/verdict" {
            reason = Some(ask_reasons.join(" · "));
        }
        let out = lua.create_table()?;
        out.set("decision", decision)?;
        out.set("categories", categories)?;
        out.set("reason", reason.clone())?;
        out.set("reasons", reasons)?;
        match decision {
            "deny" => {
                if abort {
                    out.set("abort", true)?;
                }
                if unavailable {
                    out.set("unavailable", true)?;
                }
                out.set("block", reason.unwrap_or_else(|| "denied by policy".into()))?;
            }
            d => {
                out.set("sandboxes", sandboxes.clone())?;
                if !permission_constraints.is_empty() {
                    out.set("permission_constraints", lua.create_sequence_from(permission_constraints)?)?;
                }
                out.set("scope", if permission_once { None } else { permission_scope })?;
                out.set("sandbox_grant", sandbox_grant.clone())?;
                // Compatibility for observers of a single proposal; consumers must use the list.
                if sandboxes.raw_len() == 0 {
                    out.set("sandbox", sandbox_grant)?;
                } else if sandboxes.raw_len() == 1 && sandbox_grant.is_none() {
                    out.set("sandbox", sandboxes.raw_get::<Value>(1)?)?;
                }
                if d == "allow" {
                    let transient = permission_once || permission_scope == Some("turn");
                    out.set("grant", if transient { "allow" } else { grant })?;
                    out.set("amendment", if transient { Value::Nil } else { amendment })?;
                } else {
                    out.set("amendment", ask_amendment)?;
                }
            }
        }
        Ok(out)
    }

    /// Strict rewrite chain (`tool/rewrite`, SPEC §3.2; Codex hook_runtime → exec_policy order):
    /// listeners run in order (priority, then registration); each gets a copy of the call with
    /// the arguments so far and returns `nil` (keep) or a table of new arguments, which the next
    /// listener sees. An error, timeout or non-table result fails the whole rewrite (`Err`,
    /// the caller refuses the call) — a broken rewriter must not silently let the original run.
    pub async fn rewrite(&self, event: &str, call: Table) -> mlua::Result<std::result::Result<Value, String>> {
        record_event(event);
        let lua = self.lua().clone();
        let mut args: Value = call.get("arguments")?;
        let mut tapped = MultiValue::new();
        tapped.push_back(Value::Table(call.clone()));
        self.tap_wait(event, &tapped).await;
        for (id, f, plugin) in self.listeners(event) {
            if !self.alive(event, id) {
                continue;
            }
            self.consume(event, id);
            let copy = lua.create_table()?;
            for pair in call.pairs::<Value, Value>() {
                let (k, v) = pair?;
                copy.raw_set(k, v)?;
            }
            copy.raw_set("arguments", args.clone())?;
            let span = self.begin_hook(event, &plugin, "rewrite").await;
            let fut = f.call_async::<Value>(copy);
            let mut timed_out = false;
            let checked = async {
                match self.listener_timeout(event, id) {
                    Some(d) => match tokio::time::timeout(d, fut).await {
                        Ok(r) => r,
                        Err(_) => {
                            timed_out = true;
                            Err(mlua::Error::runtime(format!("timed out after {}ms", d.as_millis())))
                        }
                    },
                    None => fut.await,
                }
            };
            let (r, busy) = crate::dispatch::timing::timed(checked).await;
            self.record_slow_callback(event, &plugin, busy);
            match r {
                Ok(Value::Nil) => self.finish_hook(span, "completed", None).await,
                Ok(t @ Value::Table(_)) => {
                    args = t;
                    self.finish_hook(span, "completed", None).await;
                }
                Ok(other) => {
                    let msg =
                        format!("rewrite by {plugin} returned a {} (nil or an arguments table)", other.type_name());
                    self.finish_hook(span, "error", Some(&msg)).await;
                    return Ok(Err(msg));
                }
                Err(e) => {
                    self.report(event, &plugin, &e);
                    let msg = format!("rewrite by {plugin} failed: {e}");
                    self.finish_hook(span, if timed_out { "timeout" } else { "error" }, Some(&msg)).await;
                    return Ok(Err(msg));
                }
            }
        }
        Ok(Ok(args))
    }
}

/// One validated policy vote (SPEC §3.2).
struct Vote {
    decision: &'static str,
    category: Option<String>,
    categories: Vec<String>,
    reason: Option<String>,
    grant: &'static str,
    abort: bool,
    unavailable: bool,
    amendment: Option<Value>,
    sandbox: Option<Value>,
    sandbox_constraints: Vec<Value>,
    sandbox_grant: Option<Value>,
    permission_constraints: Vec<Value>,
    permissions: Option<Value>,
    scope: Option<&'static str>,
}

impl Vote {
    fn of(decision: &'static str) -> Self {
        Self {
            decision,
            category: None,
            categories: Vec::new(),
            reason: None,
            grant: "allow",
            abort: false,
            unavailable: false,
            amendment: None,
            sandbox: None,
            sandbox_constraints: vec![],
            sandbox_grant: None,
            permission_constraints: vec![],
            permissions: None,
            scope: None,
        }
    }
    fn deny(reason: String) -> Self {
        Self { reason: Some(reason), ..Self::of("deny") }
    }
}

/// Strict vote validation (Cursor CLI hook output): `nil` (no objection), one of the strings
/// `"allow" | "deny" | "ask"`, or a table whose fields are all known and well-typed. Anything
/// else — an unknown decision, an unknown field, a wrong type — is invalid (`Err(why)`), which
/// the dispatcher counts as `deny`.
fn parse_vote(v: &Value) -> Result<Vote, String> {
    let decision = |s: &str| match s {
        "allow" => Ok("allow"),
        "deny" => Ok("deny"),
        "ask" => Ok("ask"),
        other => Err(format!("unknown decision `{other}` (allow, deny or ask)")),
    };
    match v {
        Value::Nil => Ok(Vote::of("allow")),
        Value::String(s) => decision(&s.to_string_lossy()).map(Vote::of),
        Value::Table(t) => {
            let mut vote = None::<Vote>;
            let mut fields: Vec<(String, Value)> = vec![];
            for pair in t.clone().pairs::<Value, Value>() {
                let (k, val) = pair.map_err(|e| e.to_string())?;
                let Value::String(k) = k else { return Err("non-string field".into()) };
                fields.push((k.to_string_lossy(), val));
            }
            if let Some((_, d)) = fields.iter().find(|(k, _)| k == "decision") {
                let Value::String(d) = d else { return Err("`decision` must be a string".into()) };
                vote = Some(Vote::of(decision(&d.to_string_lossy())?));
            }
            let mut vote = vote.ok_or("missing `decision`")?;
            for (k, val) in fields {
                match (k.as_str(), val) {
                    ("decision", _) => {}
                    ("category", Value::String(s)) if vote.decision == "ask" && !s.as_bytes().is_empty() => {
                        vote.category = Some(s.to_string_lossy());
                    }
                    ("category", Value::Nil) => {}
                    ("categories", Value::Table(list)) if vote.decision == "ask" => {
                        let len = list.raw_len();
                        let mut count = 0;
                        for pair in list.pairs::<Value, Value>() {
                            let (key, value) = pair.map_err(|e| e.to_string())?;
                            let Value::Integer(key) = key else {
                                return Err("categories must be a string array".into());
                            };
                            let Value::String(value) = value else {
                                return Err("categories must be a string array".into());
                            };
                            if key < 1 || key as usize > len || value.as_bytes().is_empty() {
                                return Err("categories must be a non-empty-string array".into());
                            }
                            count += 1;
                        }
                        if count != len {
                            return Err("categories must be a dense array".into());
                        }
                        vote.categories = list
                            .sequence_values::<String>()
                            .collect::<mlua::Result<Vec<_>>>()
                            .map_err(|e| e.to_string())?;
                    }
                    ("categories", Value::Nil) => {}
                    ("reason", Value::String(s)) => vote.reason = Some(s.to_string_lossy()),
                    ("reason", Value::Nil) => {}
                    ("grant", Value::String(g)) if vote.decision == "allow" => {
                        vote.grant = match &*g.to_string_lossy() {
                            "allow" => "allow",
                            "allow_session" => "allow_session",
                            "allow_amend" => "allow_amend",
                            other => return Err(format!("unknown grant `{other}`")),
                        }
                    }
                    ("permissions", Value::Table(profile)) if vote.decision == "allow" => {
                        validate_permissions(&profile)?;
                        vote.permissions = Some(Value::Table(profile));
                    }
                    ("permission_constraints", Value::Table(profiles)) if vote.decision == "allow" => {
                        let len = profiles.raw_len();
                        for pair in profiles.clone().pairs::<Value, Value>() {
                            let (key, profile) = pair.map_err(|e| e.to_string())?;
                            if !matches!(key, Value::Integer(i) if i > 0 && i as usize <= len) {
                                return Err("permission_constraints must be a dense list".into());
                            }
                            let Value::Table(ref table) = profile else {
                                return Err("permission constraint must be an object".into());
                            };
                            validate_permissions(table)?;
                            vote.permission_constraints.push(profile);
                        }
                        if vote.permission_constraints.len() != len {
                            return Err("permission_constraints must not contain holes".into());
                        }
                    }
                    ("scope", Value::String(scope)) if vote.decision == "allow" => {
                        vote.scope = Some(match &*scope.to_string_lossy() {
                            "turn" => "turn",
                            "session" => "session",
                            _ => return Err("scope must be turn or session".into()),
                        });
                    }
                    ("abort", Value::Boolean(b)) if vote.decision == "deny" => vote.abort = b,
                    ("unavailable", Value::Boolean(b)) if vote.decision == "deny" => vote.unavailable = b,
                    ("amendment", a @ Value::Table(_)) => vote.amendment = Some(a),
                    ("sandbox", sb @ (Value::Table(_) | Value::String(_))) => vote.sandbox = Some(sb),
                    ("sandbox_grant", sb @ (Value::Table(_) | Value::String(_))) if vote.decision != "deny" => {
                        vote.sandbox_grant = Some(sb);
                    }
                    ("sandbox_constraints", Value::Table(list)) => {
                        let len = list.raw_len();
                        for pair in list.clone().pairs::<Value, Value>() {
                            let (key, val) = pair.map_err(|e| e.to_string())?;
                            if !matches!(key, Value::Integer(i) if i > 0 && i as usize <= len)
                                || !matches!(val, Value::Table(_) | Value::String(_))
                            {
                                return Err("sandbox_constraints must be a sequence of sandbox specs".into());
                            }
                        }
                        vote.sandbox_constraints = list
                            .sequence_values::<Value>()
                            .collect::<mlua::Result<Vec<_>>>()
                            .map_err(|e| e.to_string())?;
                        if vote.sandbox_constraints.len() != len {
                            return Err("sandbox_constraints must not contain holes".into());
                        }
                    }
                    ("arguments", _) => {
                        return Err(
                            "votes can't rewrite arguments (they are frozen before voting; rewrite in `tool/rewrite`)"
                                .into(),
                        );
                    }
                    (k, val) => return Err(format!("field `{k}` ({}) not allowed here", val.type_name())),
                }
            }
            Ok(vote)
        }
        other => Err(format!("a {} is not a vote", other.type_name())),
    }
}

/// A structured permission answer is a constraint on the frozen request, never an escalation.
fn validate_permissions(profile: &Table) -> Result<(), String> {
    for pair in profile.clone().pairs::<String, Value>() {
        let (kind, value) = pair.map_err(|e| e.to_string())?;
        if !matches!(kind.as_str(), "read" | "write" | "network") {
            return Err(format!("unknown permission dimension `{kind}`"));
        }
        if kind == "network" && matches!(value, Value::Boolean(_)) {
            continue;
        }
        let Value::Table(list) = value else {
            return Err(format!("{kind} must be a list"));
        };
        let len = list.raw_len();
        for pair in list.clone().pairs::<Value, Value>() {
            let (key, value) = pair.map_err(|e| e.to_string())?;
            if !matches!(key, Value::Integer(i) if i > 0 && i as usize <= len)
                || !matches!(value, Value::String(ref s) if !s.to_string_lossy().trim().is_empty())
            {
                return Err(format!("{kind} must be a dense list of nonempty strings"));
            }
        }
        if list.clone().sequence_values::<String>().count() != len {
            return Err(format!("{kind} must not contain holes"));
        }
    }
    Ok(())
}
