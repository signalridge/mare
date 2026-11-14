//! Policy-bound cwd history query wire contract (RPC uses camelCase, Lua snake_case).

use super::*;

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryFilters {
    pub exclude_id: Option<String>,
    #[serde(default)]
    pub exclude_ids: Vec<String>,
    pub archived: Option<bool>,
    pub session_ids: Option<Vec<String>>,
    pub created_at_from: Option<String>,
    pub created_at_to: Option<String>,
    pub parent_session_ids: Option<Vec<String>>,
    pub include_root_sessions: Option<bool>,
    pub availability: Option<Vec<String>>,
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryEventFilters {
    pub seq_from: Option<usize>,
    pub seq_to: Option<usize>,
    pub time_from: Option<String>,
    pub time_to: Option<String>,
    pub event_types: Option<Vec<String>>,
    pub surfaces: Option<Vec<String>>,
}

/// Session ordering; the wire uses camelCase, `as_lua` gives the `mare.store` spelling.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum HistorySortKey {
    Relevance,
    CreatedAt,
    UpdatedAt,
}

impl HistorySortKey {
    pub fn as_lua(self) -> &'static str {
        match self {
            Self::Relevance => "relevance",
            Self::CreatedAt => "created_at",
            Self::UpdatedAt => "updated_at",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum HistorySortDirection {
    Asc,
    Desc,
}

impl HistorySortDirection {
    pub fn as_lua(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistorySearchParams {
    #[serde(default)]
    pub query: String,
    pub title_query: Option<String>,
    pub sort_key: Option<HistorySortKey>,
    pub sort_direction: Option<HistorySortDirection>,
    pub filters: Option<HistoryFilters>,
    pub event_filters: Option<HistoryEventFilters>,
    pub session_id: Option<String>,
    pub cursor: Option<String>,
    pub step_bound: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryReadParams {
    pub event_id: String,
    pub before: Option<usize>,
    pub after: Option<usize>,
    pub offset: Option<usize>,
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryTraceSessionParams {
    pub session_id: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryTraceEventParams {
    pub session_id: Option<String>,
    pub event_id: Option<String>,
    pub seq: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPosition {
    pub seq: usize,
    #[serde(alias = "text_offset")]
    pub text_offset: usize,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRank {
    #[serde(alias = "match_count")]
    pub match_count: usize,
    #[serde(alias = "document_length")]
    pub document_length: usize,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HistoryHit {
    #[serde(alias = "session_id")]
    pub session_id: String,
    #[serde(alias = "event_id")]
    pub event_id: String,
    pub title: String,
    pub snippet: String,
    pub position: HistoryPosition,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<Value>,
    #[serde(alias = "created_at", skip_serializing_if = "Option::is_none")]
    pub created_at: Option<f64>,
    #[serde(alias = "updated_at", skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub availability: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank: Option<HistoryRank>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPage {
    pub hits: Vec<HistoryHit>,
    pub cursor: Option<String>,
    pub generation: String,
    pub incomplete: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HistoryNeighbor {
    #[serde(alias = "event_id")]
    pub event_id: String,
    pub seq: usize,
    pub r#type: String,
    pub summary: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEvent {
    #[serde(alias = "session_id")]
    pub session_id: String,
    pub generation: String,
    pub seq: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk: Option<String>,
    #[serde(alias = "chunk_offset", skip_serializing_if = "Option::is_none")]
    pub chunk_offset: Option<usize>,
    #[serde(alias = "next_offset", skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    #[serde(alias = "total_bytes", skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    pub neighbors: Vec<HistoryNeighbor>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HistoryLineageHeader {
    #[serde(alias = "session_id")]
    pub session_id: String,
    pub created: Option<Value>,
    #[serde(alias = "title_available")]
    pub title_available: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HistoryLineageNode {
    pub session: HistoryLineageHeader,
    pub descendants: Vec<Self>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HistorySessionTrace {
    pub target: HistoryLineageHeader,
    pub ancestors: Vec<HistoryLineageHeader>,
    pub descendants: Vec<HistoryLineageNode>,
    pub complete: bool,
    pub root: Option<HistoryLineageHeader>,
    #[serde(alias = "parent_boundary")]
    pub parent_boundary: bool,
    #[serde(alias = "metadata_only")]
    pub metadata_only: bool,
    pub scope: String,
    pub incomplete: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEventTrace {
    #[serde(alias = "session_id")]
    pub session_id: String,
    #[serde(alias = "event_id")]
    pub event_id: String,
    pub seq: usize,
    #[serde(alias = "entry_id")]
    pub entry_id: Option<String>,
    pub r#type: String,
    pub role: Option<String>,
    pub timestamp: Option<Value>,
    pub surface: String,
    #[serde(alias = "replaced_by")]
    pub replaced_by: Option<usize>,
    #[serde(alias = "replacement_chain")]
    pub replacement_chain: Vec<usize>,
    #[serde(alias = "replaced_event_seqs")]
    pub replaced_event_seqs: Vec<usize>,
    #[serde(alias = "source_event_seqs")]
    pub source_event_seqs: Vec<usize>,
    #[serde(alias = "derived_event_seqs")]
    pub derived_event_seqs: Vec<usize>,
    pub summary: String,
    pub availability: String,
    pub incomplete: bool,
}

/// Generic query operation selected from a lifecycle-owned provider registry.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueryCallParams {
    pub operation: String,
    pub arguments: Value,
    pub provider: Option<String>,
}
