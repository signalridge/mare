//! Enforcement half of the tool execution context (SPEC §3.6 part 2; the tagging lives in
//! [`mare_shared::exec_ctx`]). Primitives call [`check`] (fs, http, net, store, apply_patch) or
//! [`spawn_sandbox`] (proc) with the *calling* thread's context: inside a tool call the
//! effective sandbox policy is enforced by core, whatever the tool plugin does; outside one
//! nothing is checked.
//!
//! Effective policy = the call's own `sandbox` spec (a per-call escalation decided before the
//! call started) or else the session's current policy ([`crate::ossandbox::current`]), with
//! the session's denied reads kept ([`crate::deny_read`]).
//! Every refusal is appended to `ctx.denials` — reliable evidence the permissions layer can
//! build targeted hints on.

use std::path::PathBuf;

use mlua::{Lua, Table, Value};

use crate::ossandbox::{Policy, PolicyUd};
use mare_shared::exec_ctx;
use mare_shared::lua::rt_err;

const FROZEN_KEY: &str = "__mare_frozen_policy";
const SOURCE_KEY: &str = "__mare_denial_sink";
const PARENT_KEY: &str = "__mare_parent_context";

#[derive(Clone)]
struct FrozenPolicy {
    policy: Option<Policy>,
    cwd: PathBuf,
    reuse: Option<crate::ossandbox::GapReuse>,
}
impl mlua::UserData for FrozenPolicy {}

pub struct Active {
    pub ctx: Table,
    pub policy: Policy,
    pub cwd: PathBuf,
    reuse: Option<crate::ossandbox::GapReuse>,
}

fn ctx_cwd(lua: &Lua, ctx: &Table) -> PathBuf {
    if let Ok(Some(c)) = ctx.get::<Option<String>>("cwd") {
        return PathBuf::from(c);
    }
    lua.globals()
        .get::<Table>("mare")
        .and_then(|m| m.get::<String>("cwd"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default())
}

/// The calling thread's context and its effective policy; `None` outside tool calls or when no
/// sandbox applies (full access).
pub fn active(lua: &Lua) -> mlua::Result<Option<Active>> {
    let Some(ctx) = exec_ctx::current(lua) else { return Ok(None) };
    if let Some(frozen) = ctx.raw_get::<Option<mlua::AnyUserData>>(FROZEN_KEY)? {
        let frozen = frozen.borrow::<FrozenPolicy>()?.clone();
        return Ok(frozen.policy.map(|policy| Active { ctx, policy, cwd: frozen.cwd, reuse: None }));
    }
    resolve(lua, ctx)
}

fn resolve(lua: &Lua, ctx: Table) -> mlua::Result<Option<Active>> {
    let cwd = ctx_cwd(lua, &ctx);
    // `sandbox = false` in a context never means "off" (SPEC §5.9): a vote or tool can't switch
    // the sandbox off by omission or `false`; only an explicit danger-full-access policy (an
    // approved escalation, or the session's own preset) runs unconfined
    let (policy, explicit) = match exec_ctx::field(&ctx, "sandbox") {
        Value::Nil | Value::Boolean(false) => (crate::ossandbox::current(lua), false),
        spec => (Policy::from_lua(lua, &spec, &cwd)?, true),
    };
    // a child call the parent's approval path approved escalates like the main agent's (SPEC
    // §5.9 part six): its own per-call policy, limited by what was approved instead of the
    // inherited ceiling
    let lift = match (explicit, exec_ctx::field(&ctx, "approval_key")) {
        (true, Value::String(key)) => {
            let id = match exec_ctx::field(&ctx, "call_id") {
                Value::String(s) => Some(s.to_string_lossy()),
                _ => None,
            };
            crate::ossandbox::lifted(lua, id.as_deref(), &key.to_string_lossy())
        }
        _ => None,
    };
    let (policy, reuse) = match lift {
        Some(limit) => match (policy, limit) {
            (p, None) => (p, None),
            (Some(p), Some(l)) => (Some(l.intersect(&p)), None),
            (None, Some(l)) => (Some(l), None),
        },
        None => crate::ossandbox::enforce_ceiling_with_gap(lua, policy),
    };
    // the session's denied reads hold whatever was approved: an escalation stays sandboxed
    // (Codex `sandboxing.rs:247-252`; [`crate::deny_read`])
    let policy = crate::deny_read::keep(lua, policy);
    Ok(policy.map(|policy| Active { ctx, policy, cwd, reuse }))
}

/// Copy the caller-owned context and freeze the effective policy before the tool starts.
fn freeze(lua: &Lua, ctx: Table) -> mlua::Result<Table> {
    let cwd = ctx_cwd(lua, &ctx);
    let resolved = resolve(lua, ctx.clone())?;
    let (mut policy, reuse) = match resolved {
        Some(active) => (Some(active.policy), active.reuse),
        None => (None, None),
    };
    if let Some(ticket) = ctx.raw_get::<Option<mlua::AnyUserData>>("__mare_gap_ticket")? {
        let ticket = ticket.borrow::<crate::ossandbox::GapTicket>()?;
        if !ticket.is_current(lua) {
            return Err(rt_err("sandbox: stale gap approval"));
        }
        let mut limit = ticket.effective();
        limit.accept_partial.retain(|cap| *cap != crate::ossandbox::Cap::FsProtect);
        policy = crate::deny_read::keep(lua, Some(limit));
    }
    freeze_policy(lua, ctx, cwd, policy, None, reuse)
}

/// A nested call can narrow the already frozen outer policy; it cannot use its own context or
/// approval key to widen it. In particular, each side that adds denies must accept its own gap.
fn freeze_nested(lua: &Lua, ctx: Table, outer: Table) -> mlua::Result<Table> {
    let cwd = ctx_cwd(lua, &ctx);
    let outer_policy = match outer.raw_get::<Option<mlua::AnyUserData>>(FROZEN_KEY)? {
        Some(ud) => ud.borrow::<FrozenPolicy>()?.policy.clone(),
        None => resolve(lua, outer.clone())?.map(|a| a.policy),
    };
    let requested = exec_ctx::field(&ctx, "sandbox");
    let inner = match requested {
        Value::Nil | Value::Boolean(false) => None,
        v => Policy::from_lua(lua, &v, &cwd)?,
    };
    if inner.as_ref().is_some_and(|p| p.profile.is_some()) {
        return Err(rt_err("sandbox: raw profile is not allowed in a nested tool call"));
    }
    let policy = match (outer_policy, inner) {
        (Some(a), Some(b)) => Some(a.intersect(&b)),
        (a, b) => a.or(b),
    };
    freeze_policy(lua, ctx, cwd, policy, Some(outer), None)
}

fn freeze_policy(
    lua: &Lua,
    ctx: Table,
    cwd: PathBuf,
    policy: Option<Policy>,
    parent: Option<Table>,
    reuse: Option<crate::ossandbox::GapReuse>,
) -> mlua::Result<Table> {
    if missing_deny_read_acceptance(&policy) {
        return Err(rt_err(format!(
            "{}: in-process tools cannot fully enforce fs_deny_read (including aliases); explicitly accept fs_deny_read as PARTIAL to run",
            crate::ossandbox::SANDBOX_INSUFFICIENT
        )));
    }
    let snapshot = lua.create_table()?;
    for pair in ctx.clone().pairs::<Value, Value>() {
        let (key, value) = pair?;
        snapshot.raw_set(key, value)?;
    }
    // Keep the denial sink private: the pipeline reads it only after a refusal occurs.
    snapshot.raw_set(SOURCE_KEY, ctx)?;
    snapshot.raw_set(PARENT_KEY, parent)?;
    snapshot.raw_set(FROZEN_KEY, lua.create_userdata(FrozenPolicy { policy, cwd, reuse: reuse.clone() })?)?;
    match reuse {
        Some(reuse) => reuse.finish(|| snapshot).ok_or_else(|| rt_err("sandbox: stale gap approval")),
        None => Ok(snapshot),
    }
}

fn missing_deny_read_acceptance(policy: &Option<Policy>) -> bool {
    policy
        .as_ref()
        .is_some_and(|p| !p.deny_read.is_empty() && !p.accept_partial.contains(&crate::ossandbox::Cap::FsDenyRead))
}

/// The tool receives a detached read-only view, never the internal execution tag.
fn public_current(lua: &Lua) -> mlua::Result<Option<Table>> {
    let Some(ctx) = exec_ctx::current(lua) else { return Ok(None) };
    let data = lua.create_table()?;
    for key in ["tool", "call_id", "cwd", "unconfined"] {
        data.raw_set(key, ctx.raw_get::<Value>(key)?)?;
    }
    if let Some(ud) = ctx.raw_get::<Option<mlua::AnyUserData>>(FROZEN_KEY)? {
        let frozen = ud.borrow::<FrozenPolicy>()?;
        let value = match &frozen.policy {
            Some(policy) => Value::Table(policy.to_lua(lua)?),
            None => Value::String(lua.create_string("danger-full-access")?),
        };
        data.raw_set("sandbox", value)?;
    }
    let sink = ctx.raw_get::<Option<Table>>(SOURCE_KEY)?.unwrap_or_else(|| ctx.clone());
    if let Some(denials) = sink.raw_get::<Option<Table>>("denials")? {
        let copy = lua.create_table()?;
        for denial in denials.sequence_values::<Table>() {
            let entry = lua.create_table()?;
            for pair in denial?.pairs::<Value, Value>() {
                let (key, value) = pair?;
                entry.raw_set(key, value)?;
            }
            copy.push(entry)?;
        }
        data.raw_set("denials", copy)?;
    }
    let view = lua.create_table()?;
    let mt = lua.create_table()?;
    mt.set("__index", data)?;
    mt.set(
        "__newindex",
        lua.create_function(|_, _: mlua::MultiValue| -> mlua::Result<()> {
            Err(rt_err("execution context is read-only"))
        })?,
    )?;
    mt.set("__metatable", false)?;
    view.set_metatable(Some(mt))?;
    Ok(Some(view))
}

fn record(lua: &Lua, a: &Active, d: &crate::ossandbox::Denial, op: &str) {
    let mut current = Some(a.ctx.clone());
    let (mut nodes, mut sinks, mut lists) =
        (std::collections::HashSet::new(), std::collections::HashSet::new(), std::collections::HashSet::new());
    while let Some(ctx) = current {
        if !nodes.insert(ctx.to_pointer() as usize) {
            break;
        }
        let sink = ctx.raw_get::<Option<Table>>(SOURCE_KEY).ok().flatten().unwrap_or_else(|| ctx.clone());
        if sinks.insert(sink.to_pointer() as usize) {
            let list = match sink.raw_get::<Value>("denials") {
                Ok(Value::Table(l)) => Some(l),
                _ => lua.create_table().ok().filter(|l| sink.raw_set("denials", l.clone()).is_ok()),
            };
            if let Some(list) = list
                && lists.insert(list.to_pointer() as usize)
                && let Ok(t) = d.to_lua(lua)
            {
                let _ = t.set("op", op);
                let _ = list.push(t);
            }
        }
        current = ctx.raw_get::<Option<Table>>(PARENT_KEY).ok().flatten();
    }
}

/// Check one operation for the calling thread. `op` = "write" | "read" | "network".
pub fn check(lua: &Lua, op: &str, target: &str) -> mlua::Result<()> {
    match active(lua)? {
        Some(a) => check_with(lua, &a, op, target),
        None => Ok(()),
    }
}

fn reject_nul_path(target: &str) -> mlua::Result<()> {
    if target.contains('\0') {
        return Err(rt_err("file path contains NUL"));
    }
    Ok(())
}

/// Check a path opened by a native Lua file API, which uses the process cwd.
pub fn check_process_path(lua: &Lua, op: &str, target: &str) -> mlua::Result<()> {
    checked_process_path(lua, op, target).map(|_| ())
}

/// Resolve exactly as a native process-cwd file operation does and use that same path to open.
pub fn checked_process_path(lua: &Lua, op: &str, target: &str) -> mlua::Result<PathBuf> {
    reject_nul_path(target)?;
    let path = PathBuf::from(target);
    let Some(a) = active(lua)? else { return Ok(path) };
    let path = if path.is_absolute() { path } else { std::env::current_dir().map_err(rt_err)?.join(path) };
    check_with(lua, &a, op, &path.to_string_lossy())?;
    Ok(path)
}

/// Anchor a native path to the process cwd while a tool context is active.
pub fn process_path(lua: &Lua, target: &str) -> mlua::Result<PathBuf> {
    reject_nul_path(target)?;
    let path = PathBuf::from(target);
    if active(lua)?.is_none() || path.is_absolute() {
        return Ok(path);
    }
    Ok(std::env::current_dir().map_err(rt_err)?.join(path))
}

/// Like [`check`] with a context captured earlier (use across `.await`: after a suspension
/// the "current thread" is no longer the caller).
pub fn check_with(lua: &Lua, a: &Active, op: &str, target: &str) -> mlua::Result<()> {
    match a.policy.check(op, target, &a.cwd) {
        Ok(()) => Ok(()),
        Err(d) => {
            record(lua, a, &d, op);
            let what = d.path.clone().or(d.host.clone()).unwrap_or_default();
            let msg = match op {
                "network" => format!("sandbox: network access to {what} denied under {} mode", a.policy.level.as_str()),
                _ => format!("sandbox: {op} {what} denied {}", a.policy.denied_marker()),
            };
            Err(rt_err(msg))
        }
    }
}

/// Record a network refusal decided outside [`crate::ossandbox::Policy::check`] (the shared
/// [`crate::netauth`] layer: a redirect hop, a name resolving to a private address) and return
/// the error to raise — the same evidence trail as every other denial.
pub fn deny_network(lua: &Lua, a: &Active, host: &str, reason: &str) -> mlua::Error {
    let d = crate::ossandbox::Denial { kind: "network", path: None, host: Some(host.to_string()) };
    record(lua, a, &d, "network");
    rt_err(format!("sandbox: network access to {host} denied under {} mode: {reason}", a.policy.level.as_str()))
}

/// Check every path of a multi-path operation (rename, apply_patch) before touching any.
pub fn check_all<'a>(lua: &Lua, op: &str, targets: impl IntoIterator<Item = &'a str>) -> mlua::Result<()> {
    for t in targets {
        check(lua, op, t)?;
    }
    Ok(())
}

/// The `sandbox` value a spawn actually uses. Inside a tool call with an effective policy the
/// context's policy wins over whatever the caller asked for (a tool can't opt out with
/// `sandbox = false`); otherwise the caller's own option stands.
pub fn spawn_sandbox(t: &Table, requested: Value) -> mlua::Result<Value> {
    let Some(lua) = t.weak_lua().try_upgrade() else { return Ok(requested) };
    if exec_ctx::current(&lua).is_some() {
        let has_profile = match &requested {
            Value::Table(spec) => !matches!(spec.get::<Value>("profile")?, Value::Nil),
            Value::UserData(ud) if ud.is::<PolicyUd>() => ud.borrow::<PolicyUd>()?.0.profile.is_some(),
            _ => false,
        };
        if has_profile {
            return Err(rt_err("sandbox: raw profile is not allowed in a tool call"));
        }
    }
    let Some(a) = active(&lua)? else { return Ok(requested) };
    if a.policy.profile.is_some() && !matches!(requested, Value::Nil | Value::Boolean(false)) {
        return Err(rt_err("sandbox: cannot narrow an opaque session profile inside a tool call"));
    }
    let policy = match requested {
        Value::Nil | Value::Boolean(false) => a.policy,
        req => match Policy::from_lua(&lua, &req, &a.cwd)? {
            // A policy reference (such as "current") can also resolve to an opaque profile.
            Some(own) if own.profile.is_some() => {
                return Err(rt_err("sandbox: raw profile is not allowed in a tool call"));
            }
            // the tool's own policy can only narrow the context's: per-dimension intersection
            Some(own) => a.policy.intersect(&own),
            None => a.policy,
        },
    };
    Ok(Value::UserData(lua.create_userdata(PolicyUd(policy))?))
}

/// Refuse a primitive that can't be confined (e.g. a PTY) while a policy is active.
pub fn refuse_unconfinable(lua: &Lua, what: &str) -> mlua::Result<()> {
    match active(lua)? {
        Some(a) => Err(rt_err(format!(
            "sandbox: {what} can't be confined under {} mode; refused (the policy can't be enforced for it)",
            a.policy.level.as_str()
        ))),
        None => Ok(()),
    }
}

/// Refuse a tool operation whose implicit file accesses cannot be checked per path yet.
pub fn refuse_deny_read(lua: &Lua, what: &str) -> mlua::Result<()> {
    if active(lua)?.is_some_and(|a| !a.policy.deny_read.is_empty()) {
        return Err(rt_err(format!("sandbox: {what} cannot be safely confined with deny_read")));
    }
    Ok(())
}

/// `mare.exec`: `run(ctx, fn, ...)` runs `fn` in a fresh thread tagged with `ctx` (used by the
/// tools service for every tool call), `current()`, `check(op, target)`; plus context
/// inheritance for `coroutine.create/wrap` and checks on the raw stdlib escape hatches
/// (`io.open`, `io.lines`, `io.output`, `os.remove`, `os.rename`; `io.popen` and
/// `os.execute` are refused while a policy is active — they can't be confined).
pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    t.set(
        "run",
        lua.create_async_function(|lua, (ctx, f, args): (Table, mlua::Function, mlua::MultiValue)| {
            // Nested runs narrow the outer policy, and all runs honor the session barrier.
            let unpoisoned = crate::exec_gate::check_unpoisoned(&lua);
            let ctx = match exec_ctx::current(&lua) {
                Some(outer) => freeze_nested(&lua, ctx, outer),
                None => crate::exec_gate::admit(&lua, &ctx).and_then(|()| freeze(&lua, ctx)),
            };
            let th = lua.create_thread(f);
            async move {
                unpoisoned?;
                let ctx = ctx?;
                let th = th?;
                exec_ctx::bind(&lua, &th, Some(ctx))?;
                let _guard = exec_ctx::ThreadGuard::new(&lua, th.clone())?;
                th.into_async::<mlua::MultiValue>(args)?.await
            }
        })?,
    )?;
    // Validate and publish a gap ticket without yielding or calling Lua after publication.
    t.set(
        "_commit_gap",
        lua.create_function(|lua, (ud, service, validator, validate): (Value, Value, Value, Value)| {
            let Some(ctx) = exec_ctx::current(lua) else { return Ok(false) };
            let Some(bound) = ctx.raw_get::<Option<mlua::AnyUserData>>("__mare_gap_ticket")? else { return Ok(false) };
            let ticket = bound.borrow::<crate::ossandbox::GapTicket>()?.clone();
            if !matches!(&ud, Value::UserData(ud) if bound.to_pointer() == ud.to_pointer()) {
                ticket.poison_if_validating();
                return Ok(false);
            }
            if !matches!((&service, &validator), (Value::Table(service), Value::Function(validator)) if ticket.matches_service(service, validator)) {
                ticket.spend();
                return Ok(false);
            }
            let Value::Function(validate) = validate else {
                ticket.poison_if_validating();
                return Ok(false);
            };
            let id = ctx.raw_get::<Option<String>>("call_id")?.unwrap_or_default();
            let key = ctx.raw_get::<Option<String>>("approval_key")?.unwrap_or_default();
            let snapshot = ctx.raw_get::<Option<String>>("approval_snapshot")?.unwrap_or_default();
            if !ticket.matches(&id, &key, &snapshot) || !ticket.begin(lua) {
                return Ok(false);
            }
            let validation = validate.call::<Value>(());
            let accepted = matches!(validation, Ok(Value::Boolean(true)));
            if !accepted {
                ticket.spend();
                return Ok(false);
            }
            let policy = crate::deny_read::keep(lua, Some(ticket.effective()));
            if missing_deny_read_acceptance(&policy) {
                ticket.spend();
                return Ok(false);
            }
            let Some(frozen) = ctx.raw_get::<Option<mlua::AnyUserData>>(FROZEN_KEY)? else {
                ticket.spend();
                return Ok(false);
            };
            let mut frozen = frozen.borrow_mut::<FrozenPolicy>()?;
            let published = ticket.publish(lua, || frozen.policy = policy);
            ticket.spend();
            Ok(published)
        })?,
    )?;
    t.set(
        "_check_gap_reuse",
        lua.create_function(|lua, ()| {
            let Some(ctx) = exec_ctx::current(lua) else { return Ok(false) };
            let Some(frozen) = ctx.raw_get::<Option<mlua::AnyUserData>>(FROZEN_KEY)? else { return Ok(false) };
            let frozen = frozen.borrow::<FrozenPolicy>()?;
            Ok(frozen.reuse.as_ref().is_none_or(|reuse| reuse.finish(|| ()).is_some()))
        })?,
    )?;
    t.set("current", lua.create_function(|lua, ()| public_current(lua))?)?;
    t.set("check", lua.create_function(|lua, (op, target): (String, String)| check(lua, &op, &target))?)?;
    // Lua's native file APIs resolve relative names against the process cwd, not the
    // tool's frozen cwd. Check the same path that the native API will open.
    t.set(
        "check_process_path",
        lua.create_function(|lua, (op, target): (String, String)| check_process_path(lua, &op, &target))?,
    )?;
    t.set("reject_nul_path", lua.create_function(|_, target: String| reject_nul_path(&target))?)?;
    t.set("refuse_unconfinable", lua.create_function(|lua, what: String| refuse_unconfinable(lua, &what))?)?;
    mare.set("exec", t.clone())?;
    exec_ctx::install_coroutine_inheritance(lua)?;
    lua.load(
        r#"local exec = ...
        local open, lines, input, output, remove, rename = io.open, io.lines, io.input, io.output, os.remove, os.rename
        local popen, execute = io.popen, os.execute
        rawset(io, "open", function(path, m)
            exec.reject_nul_path(path)
            -- Update modes can read as well as write. Check before opening, since w+
            -- truncates the file as part of opening it.
            if not m or m:find("r", 1, true) or m:find("+", 1, true) then exec.check_process_path("read", path) end
            if m and (m:find("w", 1, true) or m:find("a", 1, true) or m:find("+", 1, true)) then
                exec.check_process_path("write", path)
            end
            return open(path, m)
        end)
        rawset(io, "lines", function(path, ...) if path then exec.check_process_path("read", path) end return lines(path, ...) end)
        rawset(io, "input", function(f) if type(f) == "string" or type(f) == "number" then exec.check_process_path("read", f) end return input(f) end)
        rawset(io, "output", function(f) if type(f) == "string" or type(f) == "number" then exec.check_process_path("write", f) end return output(f) end)
        rawset(os, "remove", function(path) exec.check_process_path("write", path) return remove(path) end)
        rawset(os, "rename", function(a, b)
            exec.reject_nul_path(a) exec.reject_nul_path(b)
            exec.check_process_path("read", a) exec.check_process_path("read", b)
            exec.check_process_path("write", a) exec.check_process_path("write", b)
            return rename(a, b)
        end)
        if popen then rawset(io, "popen", function(...) exec.refuse_unconfinable("io.popen") return popen(...) end) end
        rawset(os, "execute", function(...) exec.refuse_unconfinable("os.execute") return execute(...) end)"#,
    )
    .set_name("=exec_ctx/stdlib")
    .call::<()>(t)?;
    Ok(())
}
