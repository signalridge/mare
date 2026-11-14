//! Web service calls and connection-owned backend callbacks.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebFetchParams {
    pub url: String,
    pub timeout_ms: Option<u64>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebSearchParams {
    pub queries: Vec<String>,
    pub timeout_ms: Option<u64>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebBackendParams {
    pub kind: super::WebKind,
    pub id: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WebCallbackParams {
    pub kind: super::WebKind,
    pub id: String,
    pub request: Value,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct WebSource {
    pub url: String,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub snippet: Option<String>,
    pub published_at: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct WebSearchResult {
    pub sources: Vec<WebSource>,
    pub content: Option<String>,
    pub truncated: Option<bool>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct WebFetchResult {
    pub requested_url: String,
    pub url: Option<String>,
    pub status: Option<u16>,
    pub content_type: Option<String>,
    pub content: String,
    pub truncated: Option<bool>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct WebSelectionResult {
    pub id: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum WebCallbackResult {
    Search(WebSearchResult),
    Fetch(WebFetchResult),
}

pub(super) fn extend_schema(schema: &mut Value) {
    use super::{OkResult, WebProviderInfo, WebProvidersParams, methods::*, schema::s};
    let method = |params, result| serde_json::json!({"params":params, "result":result});
    let methods = serde_json::json!({
        WEB_PROVIDERS: method(s::<WebProvidersParams>(), s::<Vec<WebProviderInfo>>()),
        WEB_SEARCH: method(s::<WebSearchParams>(), s::<WebSearchResult>()),
        WEB_FETCH: method(s::<WebFetchParams>(), s::<WebFetchResult>()),
        WEB_SELECTION: method(s::<WebProvidersParams>(), s::<WebSelectionResult>()),
        WEB_REGISTER: method(s::<WebBackendParams>(), s::<OkResult>()),
        WEB_UNREGISTER: method(s::<WebBackendParams>(), s::<OkResult>()),
    });
    schema["methods"].as_object_mut().unwrap().extend(methods.as_object().unwrap().clone());
    schema["callbacks"][WEB_CALL] = method(s::<WebCallbackParams>(), s::<WebCallbackResult>());
}
