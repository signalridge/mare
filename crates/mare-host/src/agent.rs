//! `mare.agent`: run an independent agent loop in a fresh Lua VM + task.
//! Sub-agents, workflows and teams are built on top of this.

use std::path::PathBuf;

use mlua::{Function, Lua, MultiValue, ObjectLike, Table, UserData, UserDataMethods, Value};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::{Host, HostOptions};
use mare_kernel::TapEvent;
use mare_shared::lua::{json_to_lua, lua_to_json, rt_err};

/// Lifecycle of child agents, sent to the parent host, which emits them as `agent/child-start`
/// and `agent/child-end` (the status plugin reports `working` while any runs, SPEC §5.10).
pub enum ChildEvent {
    Start {
        id: u64,
        label: Option<String>,
    },
    End {
        id: u64,
        ok: bool,
    },
    /// An approval the child needs (SPEC §5.9 part six): it bubbles up to the parent, which
    /// answers it through its own approval path (see [`ChildApproval`]).
    Approval(Box<ChildApproval>),
    /// A call the child's own vote allowed with a per-call sandbox: do the parent's rules allow
    /// it too (a shared rule escalates every child, see [`crate::approvals::shared_rule`])?
    RuleCheck(Box<crate::approvals::shared_rule::RuleCheck>),
}

/// A child's `tool/approval` request, forwarded to the parent host. A child has no UI of its own;
/// before this, everything it needed approved was `unavailable` (= denied). The parent answers
/// with the same rules as its own calls: its `tool/approval` listeners (RPC host, plugins), else
/// its interactive dialog, else `unavailable` (headless). Requests are answered one at a time, in
/// arrival order (queued, never dropped). After Claude Code (a sub-agent's permission prompt
/// shows in the main session with the agent's name) and Kimi CLI (`subagents/runner.py` routes a
/// subagent's approval requests to the root session's approval runtime, tagged with the agent).
pub struct ChildApproval {
    /// where it comes from: `{agent_id = "agent-3", id = 3, label?, task?, run_id?, phase?}`;
    /// added to the call and info as `origin`
    pub origin: serde_json::Value,
    pub call: serde_json::Value,
    pub info: serde_json::Value,
    pub verdict: serde_json::Value,
    /// the child runs with the parent's permission configuration (no spawn-time
    /// `config.plugins.permissions`): the parent's rules may resolve the request
    pub shares_rules: bool,
    /// the policy vote the child's `tool/approval` dispatch receives:
    /// `{decision = "allow", grant, amendment?}` | `{decision = "deny", abort?, unavailable?, reason?}`
    pub reply: oneshot::Sender<serde_json::Value>,
}

/// The host that owns this VM, so `mare.agent.spawn` can read the parent's permission preset.
pub struct ParentHost(pub std::sync::Weak<Host>);
pub struct ChildEvents(pub mpsc::UnboundedSender<ChildEvent>);
pub struct ChildEventsRx(pub std::sync::Mutex<Option<mpsc::UnboundedReceiver<ChildEvent>>>);
static NEXT_CHILD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub struct AgentHandle {
    events: AsyncMutex<mpsc::Receiver<TapEvent>>,
    result: AsyncMutex<Option<oneshot::Receiver<Result<serde_json::Value, String>>>>,
    done: std::sync::Mutex<Option<Result<serde_json::Value, String>>>,
    cancel: CancellationToken,
    steer: mpsc::UnboundedSender<String>,
}

impl UserData for AgentHandle {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        // next_event() -> {name, payload} | nil when finished
        m.add_async_method("next_event", |lua, this, ()| async move {
            match this.events.lock().await.recv().await {
                Some(ev) => {
                    let t = lua.create_table()?;
                    t.set("name", ev.name)?;
                    t.set("payload", json_to_lua(&lua, &ev.payload)?)?;
                    Ok(Value::Table(t))
                }
                None => Ok(Value::Nil),
            }
        });
        // wait() -> result {text, messages, usage} (raises on failure)
        m.add_async_method("wait", |lua, this, ()| async move {
            if let Some(rx) = this.result.lock().await.take() {
                let r = rx.await.unwrap_or_else(|_| Err("agent task dropped".into()));
                *this.done.lock().unwrap() = Some(r);
            }
            match this.done.lock().unwrap().clone() {
                Some(Ok(v)) => json_to_lua(&lua, &v),
                Some(Err(e)) => Err(rt_err(e)),
                None => Ok(Value::Nil),
            }
        });
        m.add_method("cancel", |_, this, ()| {
            this.cancel.cancel();
            Ok(())
        });
        m.add_method("steer", |_, this, text: String| Ok(this.steer.send(text).is_ok()));
    }
}

const LEVEL_RANK: [(&str, u8); 3] = [("read-only", 1), ("workspace-write", 2), ("danger-full-access", 3)];

/// The built-in presets by the sandbox level they expand to: the ranking used when the parent has
/// no `permissions` service to describe its presets.
fn builtin_rank(name: &str) -> Option<u8> {
    let level = match name {
        "read-only" => "read-only",
        "auto" => "workspace-write",
        "full-access" | "yolo" => "danger-full-access",
        _ => return None,
    };
    LEVEL_RANK.iter().find(|(l, _)| *l == level).map(|(_, r)| *r)
}

/// The parent's effective preset and a ranking function (by the sandbox level each preset
/// expands to; custom presets from `presets = {...}` included). `None` without a `permissions`
/// service (the plugin is disabled).
fn parent_permissions(lua: &Lua) -> Option<(String, impl Fn(&str) -> Option<u8>)> {
    let host = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade())?;
    let svc = host.service_table("permissions")?;
    let preset: String = svc.get::<Function>("preset").ok()?.call((svc.clone(), Value::Nil)).ok()?;
    let describe: Function = svc.get("describe").ok()?;
    let rank = move |name: &str| -> Option<u8> {
        let d: Option<Table> = describe.call((svc.clone(), Value::Nil, name)).ok()?;
        let level: String = d?.get("level").ok()?;
        LEVEL_RANK.iter().find(|(l, _)| *l == level).map(|(_, r)| *r)
    };
    Some((preset, rank))
}

/// SPEC §5.9 part six: a child inherits the parent's preset as its `permission_ceiling` and may
/// only be stricter. The parent's ceiling is the stricter of its permission preset and the
/// sandbox actually in force for this call (`inherited`: the exec context / per-VM policy; a
/// "custom" preset ranks by it). A caller's own `permission_ceiling` / `permission` only narrow
/// it — never widen, never get overwritten by a looser inherited value; the child's permissions
/// plugin rejects any later switch above the ceiling.
fn inherit_permissions(lua: &Lua, spec: &mut serde_json::Value, inherited: &str) {
    let svc = parent_permissions(lua);
    let rank = |name: &str| -> Option<u8> {
        match &svc {
            Some((_, r)) => r(name).or_else(|| builtin_rank(name)),
            None => builtin_rank(name),
        }
    };
    // the sandbox in force always ranks (a built-in preset name)
    let mut parent = (inherited.to_string(), builtin_rank(inherited).unwrap_or(1));
    if let Some((preset, _)) = &svc
        && let Some(r) = rank(preset)
        && r <= parent.1
    {
        parent = (preset.clone(), r);
    }
    let (parent, top) = parent;
    let narrower = |key: &str, limit: u8| -> Option<(String, u8)> {
        let name = spec.get(key)?.as_str()?.to_string();
        let r = rank(&name)?;
        (r <= limit).then_some((name, r))
    };
    let (ceiling, crank) = narrower("permission_ceiling", top).unwrap_or((parent, top));
    let permission = narrower("permission", crank).map(|(n, _)| n).unwrap_or_else(|| ceiling.clone());
    if !spec.is_object() {
        *spec = serde_json::json!({});
    }
    spec["permission_ceiling"] = ceiling.into();
    spec["permission"] = permission.into();
}

/// What the parent shows as the source of a child's approval requests.
fn origin_of(child_id: u64, spec: &serde_json::Value) -> serde_json::Value {
    let s = |k: &str| spec.get(k).and_then(|v| v.as_str()).map(str::to_string);
    // the task: an explicit `task` / `description`, else the prompt's first line (shortened)
    let task = s("task").or_else(|| s("description")).or_else(|| {
        let line = s("prompt")?.lines().find(|l| !l.trim().is_empty())?.trim().to_string();
        Some(if line.chars().count() > 80 { format!("{}…", line.chars().take(79).collect::<String>()) } else { line })
    });
    let mut o = serde_json::json!({ "agent_id": format!("agent-{child_id}"), "id": child_id });
    for (k, v) in
        [("label", s("label").or_else(|| s("name"))), ("task", task), ("run_id", s("run_id")), ("phase", s("phase"))]
    {
        if let Some(v) = v {
            o[k] = v.into();
        }
    }
    o
}

/// The child's `tool/approval` listener: every request goes to the parent and waits for its
/// answer. Parent gone / channel closed → `unavailable` (a recorded deny, SPEC §3.2).
fn bridge_approvals(
    host: &Host,
    tx: mpsc::UnboundedSender<ChildEvent>,
    origin: serde_json::Value,
    shares_rules: bool,
) -> mlua::Result<()> {
    let lua = host.lua();
    if shares_rules {
        crate::approvals::shared_rule::install(lua, tx.clone())?;
    }
    let f = lua.create_async_function(move |lua, args: MultiValue| {
        let tx = tx.clone();
        let origin = origin.clone();
        async move {
            let mut a: Vec<serde_json::Value> =
                args.into_iter().map(|v| lua_to_json(&lua, v).unwrap_or(serde_json::Value::Null)).collect();
            a.resize(3, serde_json::Value::Null);
            let (rtx, rrx) = oneshot::channel();
            let req = ChildApproval {
                origin,
                verdict: a.pop().unwrap_or_default(),
                info: a.pop().unwrap_or_default(),
                call: a.pop().unwrap_or_default(),
                shares_rules,
                reply: rtx,
            };
            let gone = || {
                serde_json::json!({ "decision": "deny", "unavailable": true,
                    "reason": "approval required but the parent session can't answer" })
            };
            let (call, verdict) = (req.call.clone(), req.verdict.clone());
            let mut vote = if tx.send(ChildEvent::Approval(Box::new(req))).is_ok() {
                rrx.await.unwrap_or_else(|_| gone())
            } else {
                gone()
            };
            // resolved by a parent rule (no dialog): lifted like a fresh call the rule allows
            let rule_lift = vote.as_object_mut().and_then(|o| o.remove("rule_lift"));
            if vote.get("decision").and_then(|d| d.as_str()) == Some("allow") {
                match rule_lift {
                    Some(spec) => {
                        crate::approvals::shared_rule::lift(&lua, &call, &spec)?;
                    }
                    None => lift_approved(&lua, &call, &verdict, vote.get("grant").and_then(|g| g.as_str()))?,
                }
            }
            json_to_lua(&lua, &vote)
        }
    })?;
    let on: Function = host.root.get("on")?;
    on.call::<Value>((host.root.clone(), "tool/approval", f))?;
    Ok(())
}

/// SPEC §5.9 part six: a child call the parent's approval path approved runs the way the main
/// agent's approved call does — with the per-call policy it was approved under (an escalation
/// outside the sandbox included), not clipped to the inherited ceiling (Codex
/// `codex_delegate.rs` answers a delegate's approval in the parent session and its orchestrator
/// runs the same escalated retry). "Allow once" covers this call; "this session" / "remember"
/// cover every identical call of this child. Recorded host-side: nothing in the child VM can
/// grant itself a lift, and a vote with no per-call policy keeps the ceiling. A ceiling that
/// restricts reads keeps them for the lifted call too: it stays sandboxed
/// (`mare_binding::deny_read`, Codex `sandboxing.rs:247-252`).
fn lift_approved(
    lua: &Lua,
    call: &serde_json::Value,
    verdict: &serde_json::Value,
    grant: Option<&str>,
) -> mlua::Result<()> {
    let (Some(key), Some(spec)) = (
        call.get("approval_key").and_then(|k| k.as_str()),
        verdict.get("sandbox").filter(|s| !s.is_null() && **s != serde_json::Value::Bool(false)),
    ) else {
        // no per-call policy (`nil` / `false` = the current one): the ceiling applies as usual
        return Ok(());
    };
    // resolved against the root the tool's execution context uses for the same spec
    let cwd = lua
        .globals()
        .get::<Table>("mare")
        .and_then(|m| m.get::<String>("cwd"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default());
    let policy = mare_binding::ossandbox::Policy::from_lua(lua, &json_to_lua(lua, spec)?, &cwd)?;
    let id = match grant {
        Some("allow_session" | "allow_amend") => None,
        _ => call.get("id").and_then(|i| i.as_str()),
    };
    mare_binding::ossandbox::lift_ceiling(lua, id, key, policy);
    Ok(())
}

/// spawn{prompt, model, effort, system, cwd, config = {plugins = {...}}, tools = {"read",...},
///       messages = {...} (fork history), plugins_only = bool}
fn spawn(lua: &Lua, opts: Table) -> mlua::Result<AgentHandle> {
    let prompt: String = opts.get("prompt")?;
    let cwd: PathBuf = opts.get::<Option<String>>("cwd")?.map(PathBuf::from).unwrap_or_else(|| {
        lua.globals()
            .get::<Table>("mare")
            .and_then(|m| m.get::<String>("cwd"))
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default())
    });
    // the sandbox in force for this call (a tool's narrowed exec context, else this VM's own
    // policy): the child starts inside it and its ceiling never exceeds it
    let parent_policy =
        mare_binding::exec_ctx::active(lua)?.map(|a| a.policy).or_else(|| mare_binding::ossandbox::current(lua));
    let inherited_preset = match parent_policy.as_ref().map(|p| p.level) {
        Some(mare_binding::ossandbox::Level::ReadOnly) => "read-only",
        Some(mare_binding::ossandbox::Level::WorkspaceWrite) => "auto",
        _ => "full-access",
    };
    let mut spec = lua_to_json(lua, Value::Table(opts.clone()))?;
    inherit_permissions(lua, &mut spec, inherited_preset);
    // inherit parent config, overlay `config` from opts
    let mut config: serde_json::Value = lua
        .globals()
        .get::<Table>("mare")
        .and_then(|m| m.get::<Value>("config"))
        .ok()
        .and_then(|v| lua_to_json(lua, v).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(over) = spec.get("config").cloned().filter(|v| v.is_object()) {
        mare_config::merge_json(&mut config, over);
    }
    for key in ["model", "effort"] {
        if let Some(v) = spec.get(key).and_then(|v| v.as_str()) {
            config[key] = serde_json::Value::String(v.into());
        }
    }
    let (ev_tx, ev_rx) = mpsc::channel(mare_kernel::TAP_CAPACITY);
    let (res_tx, res_rx) = oneshot::channel();
    let child_id = NEXT_CHILD.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let lifecycle = lua.app_data_ref::<ChildEvents>().map(|c| c.0.clone());
    if let Some(tx) = &lifecycle {
        let label = spec.get("label").or_else(|| spec.get("name")).and_then(|v| v.as_str()).map(str::to_string);
        let _ = tx.send(ChildEvent::Start { id: child_id, label });
    }
    let origin = origin_of(child_id, &spec);
    let shares_rules = crate::approvals::shared_rule::shares_parent_rules(&spec);
    if spec.get("agent_label").is_none()
        && let Some(l) = origin.get("label").cloned()
    {
        spec["agent_label"] = l;
    }
    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel::<String>();
    let cancel = CancellationToken::new();
    let cancel2 = cancel.clone();
    // A child agent gets its own VM, owned by its own thread + single-threaded runtime (the
    // actor model again); it talks to the parent only through Send channels.
    std::thread::Builder::new()
        .name("mare-agent".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = res_tx.send(Err(e.to_string()));
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            let approvals = lifecycle.clone();
            let res: Result<serde_json::Value, String> = local.block_on(&rt, async move {
                let host = Host::new_child(
                    HostOptions {
                        cwd,
                        mode: mare_shared::ui::Mode::Child,
                        config,
                        load_init: false,
                        project_trusted: false,
                        args: spec.clone(),
                        no_user_plugins: false,
                    },
                    parent_policy,
                )
                .await
                .map_err(|e| e.to_string())?;
                // the child's identity (`mare.agent_id`): background jobs it starts belong to it,
                // not to the main agent (SPEC §5.7)
                if let Ok(m) = host.lua().globals().get::<Table>("mare") {
                    let _ = m.raw_set("agent_id", format!("agent-{child_id}"));
                }
                // approvals bubble up to the parent (SPEC §5.9 part six)
                if let Some(tx) = approvals {
                    // without the bridge nobody can answer: approvals stay `unavailable` (denied)
                    if let Err(e) = bridge_approvals(&host, tx, origin, shares_rules) {
                        tracing::warn!("sub-agent approvals: {e}");
                    }
                }
                host.kernel.add_tap(ev_tx);
                let h2 = host.clone();
                let steer_task = tokio::task::spawn_local(async move {
                    while let Some(s) = steer_rx.recv().await {
                        let _ = h2.steer(&s).await;
                    }
                });
                let opts = serde_json::json!({
                    "messages": spec.get("messages").cloned().unwrap_or(serde_json::Value::Null),
                    "system": spec.get("system").cloned().unwrap_or(serde_json::Value::Null),
                    "tools": spec.get("tools").cloned().unwrap_or(serde_json::Value::Null),
                });
                let r = tokio::select! {
                    r = host.prompt(&prompt, opts) => r.map_err(|e| e.to_string()),
                    _ = cancel2.cancelled() => {
                        let _ = host.abort().await;
                        Err("cancelled".to_string())
                    }
                };
                steer_task.abort();
                host.shutdown().await;
                r
            });
            if let Some(tx) = &lifecycle {
                let _ = tx.send(ChildEvent::End { id: child_id, ok: res.is_ok() });
            }
            let _ = res_tx.send(res);
        })
        .map_err(rt_err)?;
    Ok(AgentHandle {
        events: AsyncMutex::new(ev_rx),
        result: AsyncMutex::new(Some(res_rx)),
        done: std::sync::Mutex::new(None),
        cancel,
        steer: steer_tx,
    })
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let (tx, rx) = mpsc::unbounded_channel();
    lua.set_app_data(ChildEvents(tx));
    lua.set_app_data(ChildEventsRx(std::sync::Mutex::new(Some(rx))));
    let t = lua.create_table()?;
    t.set("spawn", lua.create_function(spawn)?)?;
    crate::approvals::proposed_rule::install(lua, &t)?;
    mare.set("agent", t)?;
    Ok(())
}
