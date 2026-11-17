//! Fail-closed policy dispatch and strict vote validation (SPEC §3.2).

use std::collections::{HashMap, HashSet};

use mlua::{Function, Lua, MultiValue, Table, Value};

use crate::dispatch::events::record_event;
use crate::{Kernel, PolicyFold, PolicyMetadata};

/// The decision points of the `policy` service (mare_kernel/plugins/policy.lua reads them as
/// `prims.policy.points`): one list for the service's contract and the policy epoch.
pub(crate) const POLICY_POINTS: &[&str] = &[
    "agent/step-ready",
    "net/approval",
    "permission/verdict",
    "request/ready",
    "session/before-fork",
    "session/before-switch",
    "session/before-tree",
    "session/commit-ready",
    "session/mutation-ready",
    "tool/approval",
    "tool/approval-host",
    "tool/before",
];
/// The `policy` service's rewrite points (`prims.policy.rewrite_points`).
pub(crate) const REWRITE_POINTS: &[&str] = &["tool/rewrite"];

/// Producer-declared options for [`Kernel::policy_with`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PolicyOptions {
    /// Require at least one explicit `"allow"` vote (abstaining `nil` votes or
    /// zero listeners produce an `unavailable` `"deny"`).
    pub require_explicit_approval: bool,
}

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

    async fn call_with_listener_timeout<F>(
        &self,
        event: &str,
        id: u64,
        plugin: &str,
        call: F,
    ) -> (mlua::Result<Value>, bool)
    where
        F: std::future::Future<Output = mlua::Result<Value>>,
    {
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
        self.record_slow_callback(event, plugin, busy);
        (r, timed_out)
    }

    async fn eval_policy_listener(
        &self,
        event: &str,
        id: u64,
        f: Function,
        plugin: &str,
        args: &[Value],
        fold: &mut PolicyFoldState<'_>,
    ) -> Vote {
        let fold_kind = fold.metadata.fold;
        let f = self.policy_function(event, id, f);
        self.consume(event, id);
        let span = self.begin_hook(event, plugin, "policy").await;
        let cloned_args = args
            .iter()
            .map(|v| mare_shared::lua::deep_clone_value(self.lua(), v.clone()))
            .collect::<mlua::Result<Vec<_>>>()
            .unwrap_or_else(|_| args.to_vec());
        let call = super::events::scoped_answer(mare_shared::lua::call_async::<Value>(
            self.lua(),
            &f,
            MultiValue::from_vec(cloned_args),
        ));
        let (r, timed_out) = self.call_with_listener_timeout(event, id, plugin, call).await;
        match r {
            Ok(v) => {
                let vote = parse_vote(&v)
                    .unwrap_or_else(|why| Vote::deny(format!("invalid policy result from {plugin}: {why}")));
                let abstained = v.is_nil() || (fold_kind == PolicyFold::Approval && vote.decision == "ask");
                if !abstained && vote.decision == "allow" {
                    fold.explicitly_approved = true;
                    fold.approved_by.push(plugin.to_string());
                }
                let status = if vote.decision == "deny" { "denied" } else { "completed" };
                let err = if vote.decision == "deny" { vote.reason.as_deref() } else { None };
                self.finish_hook(span, status, err).await;
                vote
            }
            Err(e) => {
                self.report(event, plugin, &e);
                let msg = format!("policy check by {plugin} failed: {e}");
                self.finish_hook(span, if timed_out { "timeout" } else { "error" }, Some(&msg)).await;
                Vote::deny(msg)
            }
        }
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
        self.policy_with(event, args, PolicyOptions::default()).await
    }

    /// Like [`Kernel::policy`], with producer-declared [`PolicyOptions`].
    pub async fn policy_with(&self, event: &str, args: MultiValue, options: PolicyOptions) -> mlua::Result<Table> {
        record_event(event);
        self.mark_policy_event(event);
        let metadata = self.policy_metadata(event);
        // a security vote is never dropped from a tap: the producer waits for room
        // Policy callback inputs are a decision capability, not an observer event payload.
        // All policy operations use the same audit envelope; authorized hooks still get args.
        let audit = self.lua().create_table()?;
        audit.set("dispatch", "policy")?;
        self.tap_wait(event, &MultiValue::from_vec(vec![Value::Table(audit)])).await;
        let lua = self.lua().clone();
        let args: Vec<Value> =
            args.into_iter().map(|v| mare_shared::lua::deep_clone_value(&lua, v)).collect::<mlua::Result<_>>()?;
        let mut fold = PolicyFoldState::new(lua, event, metadata)?;
        let losers = self.slot_losers(event);
        for (id, f, plugin) in self.listeners(event) {
            if losers.contains(&id) || !self.alive(event, id) {
                continue;
            }
            let vote = self.eval_policy_listener(event, id, f, &plugin, &args, &mut fold).await;
            if fold.apply_vote(&plugin, vote)? {
                break;
            }
        }
        let permissions_provider = self.service_provider("permissions").map(|(p, _)| p);
        fold.finalize(options.require_explicit_approval, permissions_provider.as_deref())
    }

    /// Strict rewrite chain (`tool/rewrite`, SPEC §3.2; Codex hook_runtime → exec_policy order):
    /// listeners run in order (priority, then registration); each gets a copy of the call with
    /// the arguments so far and returns `nil` (keep) or a table of new arguments, which the next
    /// listener sees. An error, timeout or non-table result fails the whole rewrite (`Err`,
    /// the caller refuses the call) — a broken rewriter must not silently let the original run.
    pub async fn rewrite(&self, event: &str, call: Table) -> mlua::Result<std::result::Result<Value, String>> {
        record_event(event);
        self.mark_policy_event(event);
        let lua = self.lua().clone();
        let mut args: Value = call.get("arguments")?;
        let mut tapped = MultiValue::new();
        tapped.push_back(Value::Table(call.clone()));
        self.tap_wait(event, &tapped).await;
        for (id, f, plugin) in self.listeners(event) {
            if !self.alive(event, id) {
                continue;
            }
            let f = self.checked_function(event, id, f);
            self.consume(event, id);
            let copy = lua.create_table()?;
            for pair in call.pairs::<Value, Value>() {
                let (k, v) = pair?;
                copy.raw_set(k, v)?;
            }
            copy.raw_set("arguments", args.clone())?;
            let span = self.begin_hook(event, &plugin, "rewrite").await;
            let fut = super::events::scoped_answer(f.call_async::<Value>(copy));
            let (r, timed_out) = self.call_with_listener_timeout(event, id, &plugin, fut).await;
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

fn grant_rank(g: &str) -> u8 {
    match g {
        "allow_amend" => 2,
        "allow_session" => 1,
        _ => 0,
    }
}

fn freeze_lua_value(lua: &Lua, value: Value) -> mlua::Result<Value> {
    match value {
        Value::Table(_) => {
            let json = mare_shared::lua::lua_to_json(lua, value)?;
            mare_shared::lua::json_to_lua(lua, &json)
        }
        other => Ok(other),
    }
}

struct PolicyFoldState<'a> {
    lua: Lua,
    event: &'a str,
    metadata: PolicyMetadata,
    decision: &'static str,
    explicitly_approved: bool,
    approved_by: Vec<String>,
    reason: Option<String>,
    grant: &'static str,
    abort: bool,
    unavailable: bool,
    source: Option<String>,
    human_approval: Option<String>,
    amendment: Value,
    ask_amendment: Value,
    ask_reasons: Vec<String>,
    categories: Vec<String>,
    sandboxes: Table,
    sandbox_grant: Option<Value>,
    permission_constraints: Vec<Value>,
    permission_scope: Option<&'static str>,
    permission_once: bool,
    reasons: Table,
}

impl<'a> PolicyFoldState<'a> {
    fn new(lua: Lua, event: &'a str, metadata: PolicyMetadata) -> mlua::Result<Self> {
        // Every sandbox vote is a restriction; an explicit grant is a separate baseline.
        let sandboxes = lua.create_table()?;
        let reasons = lua.create_table()?;
        Ok(Self {
            lua,
            event,
            metadata,
            decision: "allow",
            explicitly_approved: false,
            approved_by: Vec::new(),
            reason: None,
            grant: "allow",
            abort: false,
            unavailable: false,
            source: None,
            human_approval: None,
            amendment: Value::Nil,
            // an `ask` vote may propose an amendment (a rule the approval dialog can offer to keep)
            ask_amendment: Value::Nil,
            ask_reasons: Vec::new(),
            categories: Vec::new(),
            sandboxes,
            sandbox_grant: None,
            permission_constraints: Vec::new(),
            permission_scope: None,
            permission_once: false,
            reasons,
        })
    }

    fn deny(&mut self, reason: impl Into<String>) -> bool {
        self.decision = "deny";
        self.reason = Some(reason.into());
        true
    }

    /// Returns `true` when folding must stop immediately (e.g. on `deny` or constraint error).
    fn apply_vote(&mut self, plugin: &str, vote: Vote) -> mlua::Result<bool> {
        if vote.decision != "allow" || vote.reason.is_some() {
            let e = self.lua.create_table()?;
            e.set("plugin", plugin)?;
            e.set("decision", vote.decision)?;
            e.set("reason", vote.reason.clone())?;
            // Preserve each proposal, even when an earlier ask owns the dialog's single
            // amendment. Security consumers must not infer a proposal from display text.
            e.set("amendment", vote.amendment.clone())?;
            self.reasons.push(e)?;
        }
        if vote.decision == "deny" {
            // the first deny is final: later listeners can't turn it into an allow
            self.decision = "deny";
            self.reason = vote.reason;
            self.abort = vote.abort;
            self.unavailable = vote.unavailable;
            self.source = vote.source;
            self.human_approval = vote.human_approval;
            return Ok(true);
        }
        self.permission_once |= (vote.permissions.is_some() || !vote.permission_constraints.is_empty())
            && vote.scope.is_none()
            && vote.grant == "allow";
        if !vote.permission_constraints.is_empty() && !self.metadata.permissions {
            return Ok(self.deny("permission_constraints is only allowed in tool/approval votes"));
        }
        for profile in vote.permission_constraints {
            self.permission_constraints.push(freeze_lua_value(&self.lua, profile)?);
        }
        if let Some(profile) = vote.permissions {
            if !self.metadata.permissions {
                return Ok(self.deny("permissions is only allowed in tool/approval votes"));
            }
            self.permission_constraints.push(freeze_lua_value(&self.lua, profile)?);
        }
        if let Some(scope) = vote.scope {
            if !self.metadata.permissions {
                return Ok(self.deny("scope is only allowed in tool/approval votes"));
            }
            if self.permission_scope != Some("turn") {
                self.permission_scope = Some(scope);
            }
        }
        if let Some(sb) = vote.sandbox {
            self.sandboxes.push(freeze_lua_value(&self.lua, sb)?)?;
        }
        for sb in vote.sandbox_constraints {
            self.sandboxes.push(freeze_lua_value(&self.lua, sb)?)?;
        }
        if let Some(sb) = vote.sandbox_grant {
            if self.event != "tool/before" {
                return Ok(self.deny("sandbox_grant is only allowed in tool/before votes"));
            }
            if self.sandbox_grant.is_some() {
                return Ok(self.deny("conflicting policy sandbox grants"));
            }
            self.sandbox_grant = Some(freeze_lua_value(&self.lua, sb)?);
        }
        if (self.event == "tool/before" || self.event == "permission/verdict") && vote.decision == "ask" {
            self.ask_reasons.push(vote.reason.clone().unwrap_or_else(|| format!("{plugin} requires approval")));
        }
        self.fold_decision(
            vote.decision,
            vote.categories,
            vote.category,
            vote.reason,
            vote.amendment,
            vote.grant,
            vote.source,
            vote.human_approval,
        );
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    fn fold_decision(
        &mut self,
        vote_decision: &'static str,
        vote_categories: Vec<String>,
        vote_category: Option<String>,
        vote_reason: Option<String>,
        vote_amendment: Option<Value>,
        vote_grant: &'static str,
        vote_source: Option<String>,
        vote_human_approval: Option<String>,
    ) {
        match vote_decision {
            "ask" => {
                let mut required = vote_categories;
                if let Some(category) = vote_category {
                    required.push(category);
                }
                if required.is_empty() {
                    required.push("tool".into());
                }
                for category in required {
                    if !self.categories.contains(&category) {
                        self.categories.push(category);
                    }
                }
                if self.metadata.fold == PolicyFold::Approval {
                    // Tri-state approval: "ask" is an explicit abstain that never
                    // overrides an allow from another listener (Codex permission_request.rs).
                    if self.reason.is_none() {
                        self.reason = vote_reason;
                    }
                } else if self.decision == "allow" {
                    self.decision = "ask";
                    self.reason = vote_reason;
                } else if self.reason.is_none() {
                    self.reason = vote_reason;
                }
                if self.ask_amendment.is_nil()
                    && let Some(a) = vote_amendment
                {
                    self.ask_amendment = a;
                }
            }
            _ => {
                if vote_human_approval.is_some() {
                    self.human_approval = vote_human_approval;
                }
                if self.metadata.fold == PolicyFold::Approval && vote_source.is_some() {
                    self.source = vote_source;
                }
                if grant_rank(vote_grant) > grant_rank(self.grant) {
                    self.grant = vote_grant;
                    if let Some(a) = vote_amendment {
                        self.amendment = a;
                    }
                }
                if self.decision == "allow" && self.reason.is_none() {
                    self.reason = vote_reason;
                }
            }
        }
    }

    fn finalize(mut self, require_explicit_approval: bool, permissions_provider: Option<&str>) -> mlua::Result<Table> {
        // Approval is an affirmative grant, unlike ordinary policy's lack of objection.
        // Empty dispatches and abstaining observers must never authorize when the producer
        // requires explicit approval or the policy fold is affirmative.
        if (require_explicit_approval || self.metadata.fold == PolicyFold::Affirmative)
            && self.decision == "allow"
            && !self.explicitly_approved
        {
            self.decision = "deny";
            self.reason = Some("access requires explicit approval".into());
            self.unavailable = true;
        }
        // Tri-state tool approval: if no listener allowed or denied (all abstained),
        // return "ask" so normal TUI/host approval continues.
        if self.metadata.fold == PolicyFold::Approval && self.decision == "allow" && !self.explicitly_approved {
            self.decision = "ask";
        }
        if self.decision == "ask" && self.event == "permission/verdict" {
            self.reason = Some(self.ask_reasons.join(" · "));
        }
        let out = self.lua.create_table()?;
        out.set("decision", self.decision)?;
        out.set("categories", self.categories)?;
        out.set("reason", self.reason.clone())?;
        out.set("reasons", self.reasons)?;
        let permissions_approved = permissions_provider.is_some_and(|p| self.approved_by.iter().any(|a| a == p));
        out.set("permissions_approved", permissions_approved)?;
        out.set("approved_by", self.lua.create_sequence_from(self.approved_by)?)?;
        if let Some(src) = self.source {
            out.set("source", src)?;
        }
        if let Some(token) = self.human_approval {
            out.set("human_approval", token)?;
        }
        match self.decision {
            "deny" => {
                if self.abort {
                    out.set("abort", true)?;
                }
                if self.unavailable {
                    out.set("unavailable", true)?;
                }
                out.set("block", self.reason.unwrap_or_else(|| "denied by policy".into()))?;
            }
            d => {
                out.set("sandboxes", self.sandboxes.clone())?;
                if !self.permission_constraints.is_empty() {
                    out.set("permission_constraints", self.lua.create_sequence_from(self.permission_constraints)?)?;
                }
                out.set("scope", if self.permission_once { None } else { self.permission_scope })?;
                out.set("sandbox_grant", self.sandbox_grant.clone())?;
                // Compatibility for observers of a single proposal; consumers must use the list.
                if self.sandboxes.raw_len() == 0 {
                    out.set("sandbox", self.sandbox_grant)?;
                } else if self.sandboxes.raw_len() == 1 && self.sandbox_grant.is_none() {
                    out.set("sandbox", self.sandboxes.raw_get::<Value>(1)?)?;
                }
                if d == "allow" {
                    let transient = self.permission_once || self.permission_scope == Some("turn");
                    out.set("grant", if transient { "allow" } else { self.grant })?;
                    out.set("amendment", if transient { Value::Nil } else { self.amendment })?;
                } else {
                    out.set("amendment", self.ask_amendment)?;
                }
            }
        }
        Ok(out)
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
    source: Option<String>,
    human_approval: Option<String>,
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
            source: None,
            human_approval: None,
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

fn parse_decision(s: &str) -> Result<&'static str, String> {
    match s {
        "allow" => Ok("allow"),
        "deny" => Ok("deny"),
        "ask" => Ok("ask"),
        other => Err(format!("unknown decision `{other}` (allow, deny or ask)")),
    }
}

fn parse_categories(list: &Table) -> Result<Vec<String>, String> {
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
    list.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>().map_err(|e| e.to_string())
}

fn parse_permission_constraints(profiles: &Table) -> Result<Vec<Value>, String> {
    let len = profiles.raw_len();
    let mut out = Vec::with_capacity(len);
    for pair in profiles.clone().pairs::<Value, Value>() {
        let (key, profile) = pair.map_err(|e| e.to_string())?;
        if !matches!(key, Value::Integer(i) if i > 0 && i as usize <= len) {
            return Err("permission_constraints must be a dense list".into());
        }
        let Value::Table(ref table) = profile else {
            return Err("permission constraint must be an object".into());
        };
        validate_permissions(table)?;
        out.push(profile);
    }
    if out.len() != len {
        return Err("permission_constraints must not contain holes".into());
    }
    Ok(out)
}

fn parse_sandbox_constraints(list: &Table) -> Result<Vec<Value>, String> {
    let len = list.raw_len();
    for pair in list.clone().pairs::<Value, Value>() {
        let (key, val) = pair.map_err(|e| e.to_string())?;
        if !matches!(key, Value::Integer(i) if i > 0 && i as usize <= len)
            || !matches!(val, Value::Table(_) | Value::String(_))
        {
            return Err("sandbox_constraints must be a sequence of sandbox specs".into());
        }
    }
    let out = list.sequence_values::<Value>().collect::<mlua::Result<Vec<_>>>().map_err(|e| e.to_string())?;
    if out.len() != len {
        return Err("sandbox_constraints must not contain holes".into());
    }
    Ok(out)
}

fn parse_vote_table(t: &Table) -> Result<Vote, String> {
    let mut vote = None::<Vote>;
    let mut fields: Vec<(String, Value)> = vec![];
    for pair in t.clone().pairs::<Value, Value>() {
        let (k, val) = pair.map_err(|e| e.to_string())?;
        let Value::String(k) = k else { return Err("non-string field".into()) };
        fields.push((k.to_string_lossy(), val));
    }
    if let Some((_, d)) = fields.iter().find(|(k, _)| k == "decision") {
        let Value::String(d) = d else { return Err("`decision` must be a string".into()) };
        vote = Some(Vote::of(parse_decision(&d.to_string_lossy())?));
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
                vote.categories = parse_categories(&list)?;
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
                vote.permission_constraints = parse_permission_constraints(&profiles)?;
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
            ("human_approval", Value::String(s)) => vote.human_approval = Some(s.to_string_lossy()),
            ("source", Value::String(s)) => {
                let s = s.to_string_lossy();
                if s.is_empty() {
                    return Err("`source` must not be empty".into());
                }
                vote.source = Some(s);
            }
            ("amendment", a @ Value::Table(_)) => vote.amendment = Some(a),
            ("sandbox", sb @ (Value::Table(_) | Value::String(_))) => vote.sandbox = Some(sb),
            ("sandbox_grant", sb @ (Value::Table(_) | Value::String(_))) if vote.decision != "deny" => {
                vote.sandbox_grant = Some(sb);
            }
            ("sandbox_constraints", Value::Table(list)) => {
                vote.sandbox_constraints = parse_sandbox_constraints(&list)?;
            }
            ("arguments", _) => {
                return Err(
                    "votes can't rewrite arguments (they are frozen before voting; rewrite in `tool/rewrite`)".into()
                );
            }
            (k, val) => return Err(format!("field `{k}` ({}) not allowed here", val.type_name())),
        }
    }
    Ok(vote)
}

/// Strict vote validation (Cursor CLI hook output): `nil` (no objection), one of the strings
/// `"allow" | "deny" | "ask"`, or a table whose fields are all known and well-typed. Anything
/// else — an unknown decision, an unknown field, a wrong type — is invalid (`Err(why)`), which
/// the dispatcher counts as `deny`.
fn parse_vote(v: &Value) -> Result<Vote, String> {
    match v {
        Value::Nil => Ok(Vote::of("allow")),
        Value::String(s) => parse_decision(&s.to_string_lossy()).map(Vote::of),
        Value::Table(t) => parse_vote_table(t),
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

/// One voter or rewriter of the `policy` service (batch-10 §2.4.3), in the order the service keeps
/// them (registration order, `prepend` first; one per decision slot, chosen by the service).
pub(crate) struct Voter {
    pub(crate) f: Function,
    /// the registrant's name, for reasons and reports
    pub(crate) owner: String,
    pub(crate) timeout: Option<std::time::Duration>,
}

impl Kernel {
    /// The policy fold over an explicit voter list (`ctx.policy:decide`): the same rules as
    /// [`Kernel::policy_with`] (first deny stops; error, timeout, cancellation or an invalid vote is
    /// a deny; strict vote parsing; arguments frozen before voting; explicit approval where the
    /// point requires it; the permissions provider check), without the listener table.
    pub(crate) async fn decide_over(
        &self,
        point: &str,
        voters: Vec<Voter>,
        args: MultiValue,
        options: PolicyOptions,
    ) -> mlua::Result<Table> {
        record_event(point);
        let metadata = self.policy_metadata(point);
        let lua = self.lua().clone();
        let args: Vec<Value> =
            args.into_iter().map(|v| mare_shared::lua::deep_clone_value(&lua, v)).collect::<mlua::Result<_>>()?;
        let mut fold = PolicyFoldState::new(lua, point, metadata)?;
        for voter in voters {
            let vote = self.eval_voter(point, &voter, &args, &mut fold).await;
            if fold.apply_vote(&voter.owner, vote)? {
                break;
            }
        }
        let permissions_provider = self.service_provider("permissions").map(|(p, _)| p);
        fold.finalize(options.require_explicit_approval, permissions_provider.as_deref())
    }

    async fn eval_voter(&self, point: &str, voter: &Voter, args: &[Value], fold: &mut PolicyFoldState<'_>) -> Vote {
        let fold_kind = fold.metadata.fold;
        let cloned = args
            .iter()
            .map(|v| mare_shared::lua::deep_clone_value(self.lua(), v.clone()))
            .collect::<mlua::Result<Vec<_>>>()
            .unwrap_or_else(|_| args.to_vec());
        let call = super::events::scoped_answer(mare_shared::lua::call_async::<Value>(
            self.lua(),
            &voter.f,
            MultiValue::from_vec(cloned),
        ));
        let r = match voter.timeout {
            Some(d) => tokio::time::timeout(d, call)
                .await
                .unwrap_or_else(|_| Err(mlua::Error::runtime(format!("timed out after {}ms", d.as_millis())))),
            None => call.await,
        };
        match r {
            Ok(v) => {
                let vote = parse_vote(&v)
                    .unwrap_or_else(|why| Vote::deny(format!("invalid policy result from {}: {why}", voter.owner)));
                let abstained = v.is_nil() || (fold_kind == PolicyFold::Approval && vote.decision == "ask");
                if !abstained && vote.decision == "allow" {
                    fold.explicitly_approved = true;
                    fold.approved_by.push(voter.owner.clone());
                }
                vote
            }
            Err(e) => {
                self.report(point, &voter.owner, &e);
                Vote::deny(format!("policy check by {} failed: {e}", voter.owner))
            }
        }
    }

    /// The strict rewrite chain over an explicit rewriter list (`ctx.policy:rewrite`): each gets a
    /// copy of the call with the arguments so far and returns nil (keep) or a table of new
    /// arguments; an error, timeout or non-table result fails the whole rewrite (`Err`).
    pub(crate) async fn rewrite_over(
        &self,
        point: &str,
        rewriters: Vec<Voter>,
        call: Table,
    ) -> mlua::Result<std::result::Result<Value, String>> {
        record_event(point);
        let lua = self.lua().clone();
        let mut args: Value = call.get("arguments")?;
        for rewriter in rewriters {
            let copy = lua.create_table()?;
            for pair in call.pairs::<Value, Value>() {
                let (k, v) = pair?;
                copy.raw_set(k, v)?;
            }
            copy.raw_set("arguments", args.clone())?;
            let fut = super::events::scoped_answer(rewriter.f.call_async::<Value>(copy));
            let r = match rewriter.timeout {
                Some(d) => tokio::time::timeout(d, fut)
                    .await
                    .unwrap_or_else(|_| Err(mlua::Error::runtime(format!("timed out after {}ms", d.as_millis())))),
                None => fut.await,
            };
            match r {
                Ok(Value::Nil) => {}
                Ok(t @ Value::Table(_)) => args = t,
                Ok(other) => {
                    return Ok(Err(format!(
                        "rewrite by {} returned a {} (nil or an arguments table)",
                        rewriter.owner,
                        other.type_name()
                    )));
                }
                Err(e) => {
                    self.report(point, &rewriter.owner, &e);
                    return Ok(Err(format!("rewrite by {} failed: {e}", rewriter.owner)));
                }
            }
        }
        Ok(Ok(args))
    }
}
