//! Headless background follow-up. After the prompt's turn completes, the run stays open while
//! background work (subagents, workflow runs, jobs) can still wake the agent. Each woken turn
//! goes through the same event tap as the first one, and the run settles on the last turn.
//!
//! Detection is generic: the `status` service state (anything not `idle` is still working) and
//! the agent's own `busy` / `wake_pending` flags. A finished task drops out of `status` a moment
//! before its plugin delivers the completion notice (an end record written, a batch window), so
//! idle must hold for [`SETTLE`] before the run settles.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use mare_host::Host;

/// How long the session must stay idle, with no wake pending, before the run settles.
const SETTLE: Duration = Duration::from_millis(500);
/// How often the waiter re-reads the session state.
const POLL: Duration = Duration::from_millis(50);

struct CompletedTurn {
    turn_id: String,
    status: String,
    usage: Option<Value>,
}

/// Every `turn/completed` of the run, in order, observed in-process from before the prompt.
#[derive(Clone, Default)]
pub(crate) struct TurnLog(Arc<Mutex<Vec<CompletedTurn>>>);

impl TurnLog {
    /// Listen for `turn/completed`; the returned function releases the listener.
    pub(crate) fn install(&self, host: &Host) -> Option<mlua::Function> {
        let (ctx, owner) = (host.kernel.host_ctx().ok()?, host.kernel.host_owner().ok()?);
        let turns = self.0.clone();
        let f = mare_shared::lua::reg::internal_sync_fn(host.lua(), move |lua, ev: mlua::Value| {
            if let Ok(payload) = mare_shared::lua::lua_to_json(lua, ev)
                && let Some(turn_id) = payload.get("turn_id").and_then(Value::as_str)
            {
                let status = payload.get("status").and_then(Value::as_str).unwrap_or("completed").to_string();
                let usage = payload.get("usage").filter(|u| u.is_object()).cloned();
                turns.lock().unwrap_or_else(|e| e.into_inner()).push(CompletedTurn {
                    turn_id: turn_id.to_string(),
                    status,
                    usage,
                });
            }
            Ok(())
        })
        .ok()?;
        host.kernel.host_on(&ctx, owner, "turn/completed", f, mare_kernel::HostOn::default()).ok()
    }

    /// Turns completed after `first`: (their ids, whether one did not complete successfully).
    fn after(&self, first: &str) -> (Vec<String>, bool) {
        let turns = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(start) = turns.iter().position(|t| t.turn_id == first) else {
            return (Vec::new(), false);
        };
        let later = &turns[start + 1..];
        (later.iter().map(|t| t.turn_id.clone()).collect(), later.iter().any(|t| t.status != "completed"))
    }

    /// Each numeric usage field summed over `first` and every turn after it.
    fn usage_sums(&self, first: &str) -> serde_json::Map<String, Value> {
        let turns = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut total = serde_json::Map::new();
        let Some(start) = turns.iter().position(|t| t.turn_id == first) else {
            return total;
        };
        for usage in turns[start..].iter().filter_map(|t| t.usage.as_ref().and_then(Value::as_object)) {
            for (key, value) in usage {
                let sum = match (total.get(key), value) {
                    (Some(Value::Number(a)), Value::Number(b)) => match (a.as_i64(), b.as_i64()) {
                        (Some(a), Some(b)) => Value::from(a.saturating_add(b)),
                        _ => Value::from(a.as_f64().unwrap_or(0.0) + b.as_f64().unwrap_or(0.0)),
                    },
                    (None, Value::Number(b)) => Value::Number(b.clone()),
                    _ => continue,
                };
                total.insert(key.clone(), sum);
            }
        }
        total
    }
}

/// A turn result that lets background work continue the run: no error, not stopped early.
fn completed(v: &Value) -> bool {
    let error = v.get("error").is_some_and(|e| !e.is_null());
    let kind = v.get("error_kind").is_some_and(|e| !e.is_null());
    let reason = v.get("termination_reason").and_then(Value::as_str);
    !error
        && !kind
        && matches!(reason, None | Some("completed"))
        && v.get("not_sent").and_then(Value::as_bool) != Some(true)
}

/// Background work is still running, or a wake-up is about to start a turn.
async fn pending(host: &Host) -> bool {
    if let Some(status) = host.service_table("status")
        && let Ok(get) = status.get::<mlua::Function>("get")
        && let Ok(mlua::Value::Table(st)) = get.call::<mlua::Value>(status)
        && st.get::<Option<String>>("state").ok().flatten().is_some_and(|s| s != "idle")
    {
        return true;
    }
    let Ok(owner) = host.kernel.host_owner() else {
        return false;
    };
    let agent = host
        .kernel
        .call_service_export(
            owner,
            None,
            mare_shared::AGENT_SERVICE_NAME,
            "get",
            serde_json::json!({}),
            CancellationToken::new(),
        )
        .await;
    agent.is_ok_and(|a| {
        a.get("busy").and_then(Value::as_bool) == Some(true)
            || a.get("wake_pending").and_then(Value::as_bool) == Some(true)
    })
}

async fn turn_result(host: &Host, turn_id: &str) -> anyhow::Result<Value> {
    let owner = host.kernel.host_owner()?;
    host.kernel
        .call_service_export(
            owner,
            None,
            mare_shared::AGENT_SERVICE_NAME,
            "wait",
            serde_json::json!({ "turn_id": turn_id }),
            CancellationToken::new(),
        )
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// What the headless run sends: the prompt (empty continues the interrupted turn), its
/// `--output-schema`, and the log of completed turns.
pub(crate) struct Prompt {
    pub(crate) text: String,
    pub(crate) output_schema: Option<Value>,
    pub(crate) log: TurnLog,
}

/// Start the headless run: the prompt's turn, then [`follow`]. A woken turn runs without
/// `--output-schema`, so a schema run ends with the prompt's own turn.
pub(crate) fn spawn_run(
    host: Arc<Host>,
    prompt: Prompt,
    stop: CancellationToken,
) -> tokio::task::JoinHandle<anyhow::Result<Value>> {
    let Prompt { text, output_schema, log } = prompt;
    let follow_background = output_schema.is_none();
    let mut opts = serde_json::Map::new();
    if let Some(schema) = output_schema {
        opts.insert("output_schema".into(), schema);
    }
    let opts = Value::Object(opts);
    tokio::task::spawn_local(async move {
        let first =
            if text.trim().is_empty() { host.continue_turn_with(opts).await } else { host.prompt(&text, opts).await };
        if !follow_background {
            return first;
        }
        follow(&host, first, &log, &stop).await
    })
}

/// Keep the run open while background work can still wake the agent, then return the last
/// turn's result. `first` comes back unchanged when no turn followed it. `stop` (the first
/// interrupt) ends the wait at once.
async fn follow(
    host: &Host,
    first: anyhow::Result<Value>,
    log: &TurnLog,
    stop: &CancellationToken,
) -> anyhow::Result<Value> {
    let Ok(first_value) = &first else {
        return first;
    };
    let Some(first_id) = first_value.get("turn_id").and_then(Value::as_str).map(str::to_string) else {
        return first;
    };
    if !completed(first_value) {
        return first;
    }
    // A wake-up spawned by the turn's own end runs after a scheduler pass.
    tokio::task::yield_now().await;
    if !pending(host).await {
        return first;
    }
    let mut idle_since: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = tokio::time::sleep(POLL) => {}
        }
        if log.after(&first_id).1 {
            break;
        }
        if pending(host).await {
            idle_since = None;
            continue;
        }
        let since = *idle_since.get_or_insert_with(tokio::time::Instant::now);
        if since.elapsed() >= SETTLE {
            break;
        }
    }
    let (later, _) = log.after(&first_id);
    let Some(last) = later.last() else {
        return first;
    };
    let mut result = turn_result(host, last).await?;
    // `settled.usage` covers the whole run, like the cost the usage plugin reports.
    if let Some(Value::Object(usage)) = result.get_mut("usage") {
        usage.extend(log.usage_sums(&first_id));
    }
    Ok(result)
}
