//! `mare.agent`: run an independent agent loop in a fresh Lua VM + task.
//! Sub-agents, workflows and teams are built on top of this.

use std::path::PathBuf;

use mlua::{Function, Lua, MultiValue, ObjectLike, Table, UserData, UserDataMethods, Value};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::agent_registry::{AgentEntry, AgentInfo, AgentRegistry, AgentStatus, AgentWaitResult, now_ms};
use crate::child_params::{carry_param_rules, inherit_params};
use crate::{Host, HostOptions};
use mare_kernel::TapEvent;
use mare_shared::lua::{json_to_lua, lua_to_json, rt_err};

pub use crate::approvals::child_events::{ChildApproval, ChildEvent, ChildEventsRx};

/// The host that owns this VM, so `mare.agent.spawn` can read the parent's permission preset.
pub struct ParentHost(pub std::sync::Weak<Host>);
pub struct ChildEvents(pub mpsc::UnboundedSender<ChildEvent>);
struct ChildBindings(std::sync::Mutex<std::collections::HashMap<u64, serde_json::Value>>);
static NEXT_CHILD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub struct AgentHandle {
    id: String,
    events: AsyncMutex<mpsc::Receiver<TapEvent>>,
    result: watch::Receiver<Option<Result<serde_json::Value, String>>>,
    cancel: CancellationToken,
    steer: mpsc::UnboundedSender<String>,
}

impl UserData for AgentHandle {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("id", |_, this, ()| Ok(this.id.clone()));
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
            // Completion belongs to the handle, never to an individual waiter. Each call
            // owns its subscription, so cancellation cannot consume a receiver or retain
            // an exclusive lock needed by a later Lua coroutine.
            let mut receiver = this.result.clone();
            let result = receiver
                .wait_for(Option::is_some)
                .await
                .map(|value| value.clone().unwrap())
                .unwrap_or_else(|_| Err("agent task dropped".into()));
            match result {
                Ok(v) => json_to_lua(&lua, &v),
                Err(e) => Err(rt_err(e)),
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

/// The session that owns this child at spawn time, even if the parent later switches.
#[derive(Clone)]
struct ParentSession {
    id: String,
    generation: String,
    children_dir: Option<String>,
}

fn parent_session_identity(lua: &Lua) -> mlua::Result<Option<ParentSession>> {
    let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade()) else { return Ok(None) };
    let Some(svc) = host.service_table("session") else { return Ok(None) };
    let info: Table = svc.get::<Function>("info")?.call((svc.clone(), Value::Nil))?;
    let disabled = info.get::<Option<bool>>("ephemeral")?.unwrap_or(false)
        || info.get::<Option<bool>>("readonly")?.unwrap_or(false);
    let children_dir = if disabled { None } else { info.get::<Option<String>>("children_dir")? };
    if children_dir.is_some() && info.get::<Option<String>>("path")?.is_none() {
        if mare_binding::exec_ctx::active(lua)?.is_some() {
            return Err(rt_err("parent session must be saved before starting a recorded child from a tool"));
        }
        let (ok, reason): (Option<bool>, Option<String>) = svc
            .get::<Function>("prepare_children")?
            .call((svc.clone(), Value::Nil))
            .map_err(|e| rt_err(format!("parent session must be saved before starting a recorded child: {e}")))?;
        if ok != Some(true) {
            return Err(rt_err(format!(
                "parent session must be saved before starting a recorded child: {}",
                reason.unwrap_or_else(|| "session writer unavailable".into())
            )));
        }
    }
    Ok(Some(ParentSession { id: info.get("id")?, generation: info.get("generation")?, children_dir }))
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
    let permission_grants = crate::approvals::permission_grants::install(lua, &host.root)?;
    if shares_rules {
        crate::approvals::shared_rule::install(lua, tx.clone())?;
    }
    let f = lua.create_async_function(move |lua, args: MultiValue| {
        let tx = tx.clone();
        let origin = origin.clone();
        let permission_grants = permission_grants.clone();
        async move {
            let cancel = args.get(3).and_then(|v| match v {
                Value::UserData(ud) => ud.borrow::<mare_binding::task::Token>().ok().map(|t| t.0.clone()),
                _ => None,
            });
            let mut a: Vec<serde_json::Value> =
                args.into_iter().take(3).map(|v| lua_to_json(&lua, v).unwrap_or(serde_json::Value::Null)).collect();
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
            let (call, info, verdict) = (req.call.clone(), req.info.clone(), req.verdict.clone());
            let mut vote = if tx.send(ChildEvent::Approval(Box::new(req))).is_ok() {
                if let Some(cancel) = cancel {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => gone(),
                        reply = rrx => if cancel.is_cancelled() { gone() } else { reply.unwrap_or_else(|_| gone()) },
                    }
                } else {
                    rrx.await.unwrap_or_else(|_| gone())
                }
            } else {
                gone()
            };
            crate::approvals::permission_grants::record(&lua, &permission_grants, &call, &info, &vote)?;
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
    // This listener waits for a person in the parent, not an ordinary policy callback.
    let options = lua.create_table()?;
    options.set("timeout_ms", false)?;
    on.call::<Value>((host.root.clone(), "tool/approval", f, options))?;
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
        verdict
            .get("sandbox_grant")
            .or_else(|| verdict.get("sandbox"))
            .filter(|s| !s.is_null() && **s != serde_json::Value::Bool(false)),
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
    let spec = lua_to_json(lua, Value::Table(opts))?;
    let (handle, _) = spawn_with_spec(lua, spec)?;
    Ok(handle)
}

fn spawn_with_spec(lua: &Lua, mut spec: serde_json::Value) -> mlua::Result<(AgentHandle, AgentInfo)> {
    let prompt = spec
        .get("prompt")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| rt_err("spawn requires a string prompt"))?;
    let registry = lua.app_data_ref::<AgentRegistry>().map(|r| r.clone()).unwrap_or_default();
    let requested_name = spec.get("name").and_then(|v| v.as_str()).map(str::to_string);
    let name_reservation = registry.reserve_name(requested_name.as_deref()).map_err(rt_err)?;
    let (scope, reservation) = lua
        .app_data_ref::<crate::agent_tree::Scope>()
        .ok_or_else(|| rt_err("agent tree unavailable"))?
        .reserve()
        .map_err(rt_err)?;
    let cwd: PathBuf = spec.get("cwd").and_then(|v| v.as_str()).map(PathBuf::from).unwrap_or_else(|| {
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
    inherit_permissions(lua, &mut spec, inherited_preset);
    // inherit parent config, overlay `config` from opts
    let parent_config = lua.globals().get::<Table>("mare").and_then(|m| m.get::<Value>("config")).ok();
    let mut config: serde_json::Value = parent_config
        .clone()
        .and_then(|v| lua_to_json(lua, v).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    let carried = carry_param_rules(lua, parent_config, &mut config)?;
    if let Some(over) = spec.get("config").cloned().filter(|v| v.is_object()) {
        mare_config::merge_json(&mut config, over);
    }
    for key in ["model", "effort"] {
        if let Some(v) = spec.get(key).and_then(|v| v.as_str()) {
            config[key] = serde_json::Value::String(v.into());
        }
    }
    // A child's independent approval gate cannot relax its parent's live override.
    // Pin the inherited gate separately from overridable plugin configuration.
    if let Some(host) = lua.app_data_ref::<ParentHost>().and_then(|p| p.0.upgrade())
        && let Some(approvals) = host.service_table("approvals")
    {
        let policy: mlua::Function = approvals.get("inheritance")?;
        let inherited: Value = policy.call((approvals.clone(), Value::Nil))?;
        spec["approval_policy_ceilings"] = lua_to_json(lua, inherited)?;
        let required: mlua::Function = approvals.get("review_required")?;
        spec["approval_review_required"] = required.call::<bool>((approvals.clone(), Value::Nil))?.into();
        let requirements: mlua::Function = approvals.get("delegation_services")?;
        let names: Vec<String> = requirements.call((approvals, Value::Nil))?;
        let mut inherited = lua
            .globals()
            .get::<Table>("mare")?
            .get::<Table>("args")?
            .get::<Option<Vec<String>>>("required_services")?
            .unwrap_or_default();
        inherited.extend(names);
        inherited.sort();
        inherited.dedup();
        spec["required_services"] = serde_json::json!(inherited);
    }
    inherit_params(lua, &mut spec, &config);
    // Forked history must be priced before the child switches from its source model.
    if let Some(schema) = spec.get("output_schema").filter(|v| !v.is_null()) {
        mare_shared::schema::OutputSchema::compile(schema.clone())
            .map_err(|e| rt_err(format!("invalid output_schema: {e}")))?;
    }
    // This is runtime state: the parent may have selected a session-only model.
    let history_model =
        if spec.get("messages").and_then(serde_json::Value::as_array).is_some_and(|messages| !messages.is_empty()) {
            let host = lua
                .app_data_ref::<ParentHost>()
                .and_then(|p| p.0.upgrade())
                .ok_or_else(|| rt_err("cannot identify the source model of forked history"))?;
            let svc = host
                .service_table("llm")
                .ok_or_else(|| rt_err("cannot identify the source model of forked history"))?;
            let current: Function = svc.get("current")?;
            let model: Table = current.call((svc, Value::Nil))?;
            Some(model.get::<String>("ref")?)
        } else {
            None
        };
    let (ev_tx, ev_rx) = mpsc::channel(mare_kernel::TAP_CAPACITY);
    let (res_tx, res_rx) = watch::channel(None);
    let child_id = NEXT_CHILD.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let lifecycle = lua.app_data_ref::<ChildEvents>().map(|c| c.0.clone());
    let parent_session = parent_session_identity(lua)?;
    let transcript = match &parent_session {
        Some(parent) if parent.children_dir.is_some() => Some(crate::child_transcript::Transcript::create(
            parent.children_dir.as_deref().unwrap(),
            &parent.id,
            &cwd,
            &spec,
        )?),
        _ => None,
    };
    let transcript_id = transcript.as_ref().map(|t| t.id.clone());
    let end_session = parent_session.as_ref().map(|p| (p.id.clone(), p.generation.clone()));
    let end_child = transcript_id.clone();
    if let (Some(parent), Some(id), Some(bindings)) =
        (&parent_session, &transcript_id, lua.app_data_ref::<ChildBindings>())
    {
        bindings.0.lock().unwrap().insert(
            child_id,
            serde_json::json!({
                "child_session_id": id, "parent_session": parent.id, "parent_generation": parent.generation
            }),
        );
    }
    let agent_id = format!("agent-{child_id}");
    let label = spec.get("label").or_else(|| spec.get("name")).and_then(|v| v.as_str()).map(str::to_string);
    let run_id = spec.get("run_id").and_then(|v| v.as_str()).map(str::to_string);
    let seq = spec.get("seq").and_then(|v| v.as_u64());
    let mut origin = origin_of(child_id, &spec);
    let task = origin.get("task").and_then(|v| v.as_str()).map(str::to_string);
    if let Some(tx) = &lifecycle {
        let parent_identity = parent_session.as_ref().map(|p| (p.id.clone(), p.generation.clone()));
        let _ = tx.send(ChildEvent::Start {
            id: child_id,
            agent_id: agent_id.clone(),
            name: requested_name.clone(),
            label: label.clone(),
            run_id: run_id.clone(),
            seq,
            task: task.clone(),
            parent_session: parent_identity,
            child_session_id: transcript_id.clone(),
        });
    }
    if let Some(parent) = &parent_session {
        origin["parent_session"] = parent.id.clone().into();
        origin["parent_generation"] = parent.generation.clone().into();
    }
    if let Some(id) = &transcript_id {
        origin["child_session_id"] = id.clone().into();
    }
    let shares_rules = crate::approvals::shared_rule::shares_parent_rules(&spec);
    let parent_net_approver = mare_binding::netauth::approver(lua);
    if spec.get("agent_label").is_none()
        && let Some(l) = origin.get("label").cloned()
    {
        spec["agent_label"] = l;
    }
    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel::<String>();
    let cancel = scope.cancel.clone();
    let cancel2 = cancel.clone();
    let cancel3 = cancel.clone();
    let entry_info = AgentInfo {
        id: agent_id.clone(),
        numeric_id: child_id,
        name: requested_name.clone(),
        label: label.clone(),
        run_id: run_id.clone(),
        seq,
        task,
        parent_session: parent_session.as_ref().map(|p| p.id.clone()),
        parent_generation: parent_session.as_ref().map(|p| p.generation.clone()),
        child_session_id: transcript_id.clone(),
        status: AgentStatus::Running,
        started_at_ms: now_ms(),
        ended_at_ms: None,
        error: None,
    };
    registry.insert(
        name_reservation,
        AgentEntry {
            info: entry_info.clone(),
            result_rx: res_rx.clone(),
            cancel: cancel.clone(),
            steer: steer_tx.clone(),
        },
    );
    // A child agent gets its own VM, owned by its own thread + single-threaded runtime (the
    // actor model again); it talks to the parent only through Send channels.
    let on_spawn_error = lifecycle.clone();
    let failed_session = end_session.clone();
    let failed_child = end_child.clone();
    let failed_agent_id = agent_id.clone();
    let failed_name = requested_name.clone();
    let failed_label = label.clone();
    let failed_run_id = run_id.clone();
    let thread_registry = registry.clone();
    let thread_agent_id = agent_id.clone();
    let thread_name = requested_name;
    let thread_label = label;
    let thread_run_id = run_id;
    std::thread::Builder::new()
        .name("mare-agent".into())
        .spawn(move || {
            let _reservation = reservation;
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    let msg = e.to_string();
                    if let Some(mut transcript) = transcript {
                        let _ = transcript.close(false);
                    }
                    thread_registry.mark_finished(&thread_agent_id, AgentStatus::Failed, Some(msg.clone()));
                    if let Some(tx) = &lifecycle {
                        let _ = tx.send(ChildEvent::End {
                            id: child_id,
                            agent_id: thread_agent_id,
                            name: thread_name,
                            label: thread_label,
                            ok: false,
                            status: "failed".into(),
                            run_id: thread_run_id,
                            seq,
                            parent_session: end_session.clone(),
                            child_session_id: end_child.clone(),
                            text: None,
                            error: Some(msg.clone()),
                            usage: None,
                        });
                    }
                    let _ = res_tx.send(Some(Err(msg)));
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            let approvals = lifecycle.clone();
            let cleanup_scope = scope.clone();
            let transcript = transcript.map(|t| std::rc::Rc::new(std::cell::RefCell::new(t)));
            let cleanup_transcript = transcript.clone();
            let mut res: Result<serde_json::Value, String> = local.block_on(&rt, async move {
                if cancel2.is_cancelled() {
                    return Err("cancelled".into());
                }
                let startup = Host::new_child(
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
                    carried,
                    scope.clone(),
                    parent_net_approver,
                );
                let host = tokio::select! {
                    biased;
                    _ = cancel2.cancelled() => return Err("cancelled".into()),
                    host = startup => host.map_err(|e| e.to_string())?,
                };
                if let Some(t) = &transcript {
                    crate::child_transcript::install(&host, t.clone()).map_err(|e| e.to_string())?;
                }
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
                    "history_model": history_model,
                    "system": spec.get("system").cloned().unwrap_or(serde_json::Value::Null),
                    "tools": spec.get("tools").cloned().unwrap_or(serde_json::Value::Null),
                    "output_schema": spec.get("output_schema").cloned().unwrap_or(serde_json::Value::Null),
                });
                let r = tokio::select! {
                    biased;
                    _ = cancel2.cancelled() => {
                        let _ = host.abort().await;
                        Err("cancelled".to_string())
                    },
                    r = host.prompt(&prompt, opts) => r.map_err(|e| e.to_string()),
                };
                steer_task.abort();
                let persist_error = host.service_table("agent").and_then(|svc| {
                    svc.get::<Function>("persist_error")
                        .ok()?
                        .call::<Option<String>>((svc.clone(), Value::Nil))
                        .ok()
                        .flatten()
                });
                host.shutdown().await;
                if let Some(error) = persist_error {
                    return Err(format!("child transcript persistence failed: {error}"));
                }
                r
            });
            let was_cancelled = cancel3.is_cancelled();
            local.block_on(&rt, cleanup_scope.drain());
            if let Some(t) = cleanup_transcript {
                let ok = res.as_ref().is_ok_and(|v| v.get("error").is_none_or(serde_json::Value::is_null));
                if let Err(e) = t.borrow_mut().close(ok)
                    && res.is_ok()
                {
                    res = Err(format!("closing child transcript: {e:#}"));
                }
            }
            let ok = res.as_ref().is_ok_and(|v| v.get("error").is_none_or(serde_json::Value::is_null));
            let error_msg = match &res {
                Ok(v) => v.get("error").and_then(|e| e.as_str()).map(str::to_string),
                Err(e) => Some(e.clone()),
            };
            let (status, status_str) = if ok {
                (AgentStatus::Completed, "completed")
            } else if was_cancelled || error_msg.as_deref() == Some("cancelled") {
                (AgentStatus::Cancelled, "cancelled")
            } else {
                (AgentStatus::Failed, "failed")
            };
            thread_registry.mark_finished(&thread_agent_id, status, error_msg.clone());
            if let Some(tx) = &lifecycle {
                let text = res.as_ref().ok().and_then(|v| v.get("text").and_then(|t| t.as_str())).map(str::to_string);
                let usage = res.as_ref().ok().and_then(|v| v.get("usage").cloned());
                let _ = tx.send(ChildEvent::End {
                    id: child_id,
                    agent_id: thread_agent_id,
                    name: thread_name,
                    label: thread_label,
                    ok,
                    status: status_str.into(),
                    run_id: thread_run_id,
                    seq,
                    parent_session: end_session,
                    child_session_id: end_child,
                    text,
                    error: error_msg,
                    usage,
                });
            }
            let _ = res_tx.send(Some(res));
        })
        .map_err(|e| {
            let msg = e.to_string();
            registry.mark_finished(&failed_agent_id, AgentStatus::Failed, Some(msg.clone()));
            if let Some(tx) = on_spawn_error {
                let _ = tx.send(ChildEvent::End {
                    id: child_id,
                    agent_id: failed_agent_id,
                    name: failed_name,
                    label: failed_label,
                    ok: false,
                    status: "failed".into(),
                    run_id: failed_run_id,
                    seq,
                    parent_session: failed_session,
                    child_session_id: failed_child,
                    text: None,
                    error: Some(msg),
                    usage: None,
                });
            }
            rt_err(e)
        })?;
    Ok((
        AgentHandle { id: agent_id, events: AsyncMutex::new(ev_rx), result: res_rx, cancel, steer: steer_tx },
        entry_info,
    ))
}

impl Host {
    pub fn agent_registry(&self) -> AgentRegistry {
        self.lua().app_data_ref::<AgentRegistry>().map(|r| r.clone()).unwrap_or_default()
    }

    pub fn agent_spawn(&self, spec: serde_json::Value) -> anyhow::Result<AgentInfo> {
        let (_, info) = spawn_with_spec(self.lua(), spec).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(info)
    }

    pub fn agent_list(&self) -> Vec<AgentInfo> {
        self.agent_registry().list()
    }

    pub fn agent_get(&self, id_or_name: &str) -> Option<AgentInfo> {
        self.agent_registry().get(id_or_name)
    }

    pub async fn agent_wait(
        &self,
        id_or_name: &str,
        timeout_ms: Option<u64>,
        cancel: Option<CancellationToken>,
    ) -> Result<AgentWaitResult, String> {
        self.agent_registry().wait(id_or_name, timeout_ms, cancel).await
    }

    pub fn agent_steer(&self, id_or_name: &str, text: String) -> Result<bool, String> {
        self.agent_registry().steer(id_or_name, text)
    }

    pub fn agent_cancel(&self, id_or_name: &str) -> Result<bool, String> {
        self.agent_registry().cancel(id_or_name)
    }
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let (tx, rx) = mpsc::unbounded_channel();
    lua.set_app_data(AgentRegistry::default());
    lua.set_app_data(ChildEvents(tx));
    lua.set_app_data(ChildBindings(std::sync::Mutex::new(std::collections::HashMap::new())));
    lua.set_app_data(ChildEventsRx(std::sync::Mutex::new(Some(rx))));
    let t = lua.create_table()?;
    t.set("spawn", lua.create_function(spawn)?)?;
    t.set(
        "list",
        lua.create_function(|lua, ()| {
            let list = lua.app_data_ref::<AgentRegistry>().map(|r| r.list()).unwrap_or_default();
            json_to_lua(lua, &serde_json::to_value(list).map_err(rt_err)?)
        })?,
    )?;
    t.set(
        "get",
        lua.create_function(|lua, id: String| {
            let item = lua.app_data_ref::<AgentRegistry>().and_then(|r| r.get(&id));
            match item {
                Some(info) => json_to_lua(lua, &serde_json::to_value(info).map_err(rt_err)?),
                None => Ok(Value::Nil),
            }
        })?,
    )?;
    t.set(
        "wait",
        lua.create_async_function(|lua, (id, opts): (String, Option<Table>)| async move {
            let reg = lua
                .app_data_ref::<AgentRegistry>()
                .map(|r| r.clone())
                .ok_or_else(|| rt_err("agent registry unavailable"))?;
            let timeout_ms = opts.as_ref().and_then(|o| o.get::<Option<u64>>("timeout_ms").ok().flatten());
            let cancel =
                opts.as_ref().and_then(|o| o.get::<Option<Value>>("cancel").ok().flatten()).and_then(|v| match v {
                    Value::UserData(ud) => ud.borrow::<mare_binding::task::Token>().ok().map(|t| t.0.clone()),
                    _ => None,
                });
            let res = reg.wait(&id, timeout_ms, cancel).await.map_err(rt_err)?;
            json_to_lua(&lua, &serde_json::to_value(res).map_err(rt_err)?)
        })?,
    )?;
    t.set(
        "steer",
        lua.create_function(|lua, (id, text): (String, String)| {
            let reg = lua
                .app_data_ref::<AgentRegistry>()
                .map(|r| r.clone())
                .ok_or_else(|| rt_err("agent registry unavailable"))?;
            reg.steer(&id, text).map_err(rt_err)
        })?,
    )?;
    t.set(
        "cancel",
        lua.create_function(|lua, id: String| {
            let reg = lua
                .app_data_ref::<AgentRegistry>()
                .map(|r| r.clone())
                .ok_or_else(|| rt_err("agent registry unavailable"))?;
            reg.cancel(&id).map_err(rt_err)
        })?,
    )?;
    // Only bindings minted by this host are eligible to join a live row to a transcript.
    t.set(
        "identity",
        lua.create_function(|lua, id: u64| {
            let binding = lua.app_data_ref::<ChildBindings>().and_then(|b| b.0.lock().ok()?.get(&id).cloned());
            match binding {
                Some(binding) => json_to_lua(lua, &binding),
                None => Ok(Value::Nil),
            }
        })?,
    )?;
    // what of a config value would not reach a sub-agent's VM (functions it can't carry)
    t.set("uncarried", lua.create_function(|lua, v: Value| mare_shared::carry::uncarried(lua, v))?)?;
    crate::approvals::proposed_rule::install(lua, &t)?;
    mare.set("agent", t)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };

    fn assert_pending(future: std::pin::Pin<&mut impl Future>) {
        assert!(matches!(future.poll(&mut Context::from_waker(Waker::noop())), Poll::Pending));
    }

    async fn cancelled_wait_preserves_result(outcome: Option<Result<serde_json::Value, String>>) {
        let lua = Lua::new();
        let (tx, rx) = watch::channel(None);
        let (_events_tx, events) = mpsc::channel(1);
        let (steer, _steer_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let handle = lua
            .create_userdata(AgentHandle {
                id: "agent-1".into(),
                events: AsyncMutex::new(events),
                result: rx,
                cancel: cancel.clone(),
                steer,
            })
            .unwrap();
        let mut first = Box::pin(handle.call_async_method::<Value>("wait", ()));
        let mut second = Box::pin(handle.call_async_method::<Value>("wait", ()));
        assert_pending(first.as_mut());
        assert_pending(second.as_mut());
        drop(first);
        // Cancellation only drops this wait; the child and the second waiter remain live.
        assert!(!cancel.is_cancelled());
        assert_pending(second.as_mut());
        let expected = outcome.clone().unwrap_or_else(|| Err("agent task dropped".into()));
        match outcome {
            Some(result) => {
                tx.send(Some(result)).unwrap();
            }
            None => drop(tx),
        }
        let result = second.await;
        let repeated = handle.call_async_method::<Value>("wait", ()).await;
        for actual in [result, repeated] {
            match &expected {
                Ok(value) => assert_eq!(lua_to_json(&lua, actual.unwrap()).unwrap(), *value),
                Err(error) => assert!(actual.unwrap_err().to_string().contains(error)),
            }
        }
    }

    #[tokio::test]
    async fn cancelled_agent_wait_preserves_completion() {
        cancelled_wait_preserves_result(Some(Ok(serde_json::json!({"text": "finished"})))).await;
    }

    #[tokio::test]
    async fn cancelled_agent_wait_preserves_error() {
        cancelled_wait_preserves_result(Some(Err("child failed".into()))).await;
    }

    #[tokio::test]
    async fn cancelled_agent_wait_preserves_sender_drop() {
        cancelled_wait_preserves_result(None).await;
    }
}
