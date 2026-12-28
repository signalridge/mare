//! ACP `session_info_update`: tell the client when the session's title changes. Every rename
//! (`/name`, the session service's `update`, a title plugin) emits `session/named`; an empty
//! name clears the title.

use agent_client_protocol::v1::schema::{SessionInfoUpdate, SessionUpdate};
use serde_json::Value as J;

/// The kernel event carrying a session rename.
pub(super) const NAMED_EVENT: &str = "session/named";

/// Map a `session/named` payload (`{ name }`) to a `session_info_update` carrying the title.
pub(super) fn title_update(p: &J) -> Option<J> {
    let title = p.get("name").and_then(J::as_str).filter(|name| !name.is_empty()).map(str::to_owned);
    serde_json::to_value(SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new().title(title))).ok()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::title_update;

    #[test]
    fn rename_carries_the_title_and_an_empty_name_clears_it() {
        assert_eq!(
            title_update(&json!({ "name": "Parser work" })),
            Some(json!({ "sessionUpdate": "session_info_update", "title": "Parser work" }))
        );
        assert_eq!(
            title_update(&json!({ "name": "" })),
            Some(json!({ "sessionUpdate": "session_info_update", "title": null }))
        );
    }
}
