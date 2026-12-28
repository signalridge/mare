//! `session/load` history replay: the current branch of the session journal
//! (`session.path_to`), so a compacted session reopens with the conversation from before its
//! compactions, each compaction replayed where it happened (only to clients that advertise
//! compaction updates). Abandoned branches stay out. Messages still in the model context replay
//! as the agent holds them (pruned tool output, offloaded images); older ones as written. The
//! model context itself is left as restored.

use std::collections::HashMap;

use mare_host::Host;
use mare_shared::lua::lua_to_json;
use mlua::{MultiValue, Value};
use serde_json::{Value as J, json};

use super::helpers::{ReplayMessage, TranslateOpts, messages_to_updates_with_context, tool_metadata_map};

/// The `session/update` notifications replaying the restored session's history.
pub(super) async fn history_updates(host: &Host, compaction_updates: bool) -> anyhow::Result<Vec<J>> {
    let tool_info = tool_metadata_map(host).await;
    let messages = current_branch(host).await?;
    let opts = TranslateOpts { cwd: Some(host.cwd()), compaction_updates, context_window: None };
    Ok(messages_to_updates_with_context(&messages, &tool_info, opts))
}

fn non_empty_string(value: Value) -> Option<String> {
    match value {
        Value::String(s) => s.to_str().ok().map(|s| s.to_string()).filter(|s| !s.is_empty()),
        _ => None,
    }
}

/// The restored model context (`agent.messages`) keyed by journal entry id, asking
/// `session.entry_id` before converting each Lua table to JSON so table identity matches.
async fn context_by_entry(host: &Host) -> anyhow::Result<HashMap<String, J>> {
    let res = host.call_service("agent", "messages", MultiValue::new()).await?;
    let Some(Value::Table(messages)) = res.into_iter().next() else {
        return Ok(HashMap::new());
    };
    let mut out = HashMap::new();
    for message in messages.sequence_values::<Value>() {
        let message = message?;
        let entry_id = host
            .call_service("session", "entry_id", MultiValue::from_vec(vec![message.clone()]))
            .await
            .ok()
            .and_then(|mv| mv.into_iter().next())
            .and_then(non_empty_string);
        if let Some(id) = entry_id {
            out.insert(id, lua_to_json(host.lua(), message)?);
        }
    }
    Ok(out)
}

/// Message and compaction entries on the path to the current leaf, in order. A compaction
/// becomes the `compaction` marker message the translator turns into `compaction_update`.
async fn current_branch(host: &Host) -> anyhow::Result<Vec<ReplayMessage>> {
    let mut context = context_by_entry(host).await?;
    let res = host.call_service("session", "path_to", MultiValue::new()).await?;
    let Some(Value::Table(path)) = res.into_iter().next() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for entry in path.sequence_values::<mlua::Table>() {
        let entry = entry?;
        let Some(entry_id) = non_empty_string(entry.get("entry_id")?) else { continue };
        let message = match non_empty_string(entry.get("type")?).as_deref() {
            Some("message") => match context.remove(&entry_id) {
                Some(message) => message,
                None => lua_to_json(host.lua(), entry.get::<Value>("message")?)?,
            },
            Some("compaction") => {
                json!({ "role": "user", "compaction": true, "summary": non_empty_string(entry.get("summary")?) })
            }
            _ => continue,
        };
        out.push(ReplayMessage { message, entry_id: Some(entry_id) });
    }
    Ok(out)
}
