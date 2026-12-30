//! How a finished turn answers `session/prompt`: an ACP stop reason, or the error the request
//! fails with.

use serde_json::Value as J;

use super::AcpErr;

fn is_refusal_error(v: &J) -> bool {
    if v["error_kind"] == "refusal" {
        return true;
    }
    v["error"]["code"].as_str().is_some_and(|code| {
        code == "refusal" || code.ends_with(".refusal") || code == "provider.filtered" || code == "content_filter"
    })
}

fn error_message(v: &J) -> String {
    v["error"]["message"].as_str().or_else(|| v["error"].as_str()).unwrap_or("error").to_string()
}

fn last_message_stop_reason(v: &J) -> Option<&str> {
    v["messages"].as_array()?.last()?.get("stop_reason")?.as_str()
}

/// Map a completed `agent.prompt` / `agent.wait` JSON record into an ACP `StopReason` tag.
pub(super) fn map_turn_result(res: &anyhow::Result<J>) -> Result<String, AcpErr> {
    match res {
        Err(e) => Err(AcpErr::Internal(e.to_string())),
        Ok(v)
            if v["error_kind"] == "aborted"
                || v["error"]["code"] == "aborted"
                || v["error"]["code"] == "cancelled"
                || v["status"] == "cancelled"
                || v["termination_reason"] == "interrupted" =>
        {
            Ok("cancelled".into())
        }
        Ok(v)
            if v["termination_reason"] == "turn_limit"
                || v["error_kind"] == "max_turns"
                || v["error"]["code"] == "agent.max_turns" =>
        {
            Ok("max_turn_requests".into())
        }
        Ok(v) if is_refusal_error(v) => Ok("refusal".into()),
        // Logging in would fix it: the prompt was refused before sending, or the provider
        // rejected the credential mid-turn.
        Ok(v) if v["error_kind"] == "auth" => Err(AcpErr::AuthRequired(error_message(v))),
        Ok(v) if !v["error"].is_null() => Err(AcpErr::Internal(error_message(v))),
        Ok(v)
            if matches!(
                v["stop_reason"].as_str().or_else(|| last_message_stop_reason(v)),
                Some("filtered" | "refusal")
            ) =>
        {
            Ok("refusal".into())
        }
        Ok(v)
            if v["truncated"].as_bool().unwrap_or_else(|| {
                v["stop_reason"].as_str().or_else(|| last_message_stop_reason(v)) == Some("length")
            }) =>
        {
            Ok("max_tokens".into())
        }
        _ => Ok("end_turn".into()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn map_turn_result_recognizes_all_cancel_and_stop_reason_shapes() {
        assert_eq!(map_turn_result(&Ok(json!({ "error_kind": "aborted" }))).ok().as_deref(), Some("cancelled"));
        assert_eq!(map_turn_result(&Ok(json!({ "error": { "code": "aborted" } }))).ok().as_deref(), Some("cancelled"));
        assert_eq!(
            map_turn_result(&Ok(json!({ "error": { "code": "cancelled", "message": "cancelled" } }))).ok().as_deref(),
            Some("cancelled")
        );
        assert_eq!(
            map_turn_result(&Ok(json!({ "status": "cancelled", "error": { "code": "error", "message": "stopped" } })))
                .ok()
                .as_deref(),
            Some("cancelled")
        );
        assert_eq!(
            map_turn_result(&Ok(json!({ "termination_reason": "interrupted" }))).ok().as_deref(),
            Some("cancelled")
        );
        assert_eq!(
            map_turn_result(&Ok(json!({ "termination_reason": "turn_limit", "error": { "code": "agent.max_turns", "message": "max turns reached" } })))
                .ok()
                .as_deref(),
            Some("max_turn_requests")
        );
        assert_eq!(
            map_turn_result(&Ok(
                json!({ "error_kind": "max_turns", "error": { "code": "max_turns", "message": "limit" } })
            ))
            .ok()
            .as_deref(),
            Some("max_turn_requests")
        );
        assert_eq!(
            map_turn_result(&Ok(
                json!({ "error_kind": "refusal", "error": { "code": "llm.refusal", "message": "refused" } })
            ))
            .ok()
            .as_deref(),
            Some("refusal")
        );
        assert_eq!(
            map_turn_result(&Ok(json!({ "error": { "code": "provider.filtered", "message": "blocked by filter" } })))
                .ok()
                .as_deref(),
            Some("refusal")
        );
        assert_eq!(
            map_turn_result(&Ok(json!({ "messages": [{ "stop_reason": "filtered" }] }))).ok().as_deref(),
            Some("refusal")
        );
        assert_eq!(
            map_turn_result(&Ok(json!({ "messages": [{ "stop_reason": "refusal" }] }))).ok().as_deref(),
            Some("refusal")
        );
        assert_eq!(map_turn_result(&Ok(json!({ "truncated": true }))).ok().as_deref(), Some("max_tokens"));
        assert_eq!(
            map_turn_result(&Ok(json!({ "truncated": false, "stop_reason": "length" }))).ok().as_deref(),
            Some("end_turn")
        );
        assert_eq!(
            map_turn_result(&Ok(json!({ "truncated": false, "messages": [{ "stop_reason": "length" }] })))
                .ok()
                .as_deref(),
            Some("end_turn")
        );
        assert_eq!(map_turn_result(&Ok(json!({ "stop_reason": "length" }))).ok().as_deref(), Some("max_tokens"));
        assert_eq!(
            map_turn_result(&Ok(json!({ "stop_reason": "stop", "messages": [{ "stop_reason": "length" }] })))
                .ok()
                .as_deref(),
            Some("end_turn")
        );
        assert_eq!(
            map_turn_result(&Ok(json!({ "messages": [{ "stop_reason": "length" }] }))).ok().as_deref(),
            Some("max_tokens")
        );
        assert_eq!(map_turn_result(&Ok(json!({ "status": "completed" }))).ok().as_deref(), Some("end_turn"));
        assert!(map_turn_result(&Ok(json!({ "error": { "code": "internal", "message": "boom" } }))).is_err());
        assert!(
            map_turn_result(&Ok(json!({
                "messages": [{ "stop_reason": "filtered" }],
                "error": { "code": "save_failed", "message": "disk full" }
            })))
            .is_err(),
            "persistence error alongside filtered stop_reason must return Internal error, not refusal"
        );
        assert!(
            map_turn_result(&Ok(json!({
                "messages": [{ "stop_reason": "refusal" }],
                "error": { "code": "save_failed", "message": "disk full" }
            })))
            .is_err(),
            "persistence error alongside refusal stop_reason must return Internal error, not refusal"
        );
    }
}
