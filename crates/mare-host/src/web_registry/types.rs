//! Public data types of the web registry: listener/route/asset/panel descriptors, change
//! events, provenance metadata and asset resolution outcomes.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;

use mare_plugin_manager::ContentHashStatus;
use mare_shared::web_panel::PanelSpecV1;

use crate::web_assets::VerifiedAssetIndex;

/// Caller-scoped panel readiness snapshot tuple `(plugin, panel_id, ready, unavailable_reason, methods)`.
pub type PanelReadinessFingerprint = (String, String, bool, Option<String>, Vec<String>);

/// HTTP cache policy for a resolved static asset representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssetCachePolicy {
    NoStore,
    PrivateNoCache,
    PrivateImmutable,
}

impl AssetCachePolicy {
    pub fn as_header_value(self) -> &'static str {
        match self {
            Self::NoStore => "no-store",
            Self::PrivateNoCache => "private, no-cache",
            Self::PrivateImmutable => "private, max-age=31536000, immutable",
        }
    }
}

/// Verified build/checkout provenance status of a registered static asset mount.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceStatus {
    ReleaseVerified,
    CommitPin,
    LocalDev,
    Unverified,
    Mismatch,
}

impl ProvenanceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReleaseVerified => "release_verified",
            Self::CommitPin => "commit_pin",
            Self::LocalDev => "local_dev",
            Self::Unverified => "unverified",
            Self::Mismatch => "mismatch",
        }
    }
}

/// Structured panel declaration conflict diagnostic (`webserver.panel_conflict`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PanelConflictDiagnostic {
    pub code: String,
    pub plugin: String,
    pub panel_id: String,
    pub message: String,
}

/// Verified provenance metadata surfaced on panels and asset mounts.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ProvenanceInfo {
    pub status: ProvenanceStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_tag: Option<String>,
}

/// Evaluated panel descriptor returned by `webserver.list_panels`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct WebPanelInfo {
    pub panel_id: String,
    pub plugin: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub slot: String,
    pub entry: String,
    pub entry_url: String,
    pub scope: String,
    #[serde(default)]
    pub requires_services: Vec<mare_shared::web_panel::PanelServiceRequirement>,
    #[serde(default)]
    pub methods: Vec<String>,
    pub order: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_epoch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dist_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ProvenanceInfo>,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

impl WebPanelInfo {
    /// Whether this panel's lifecycle is scoped to individual sessions (`scope == "session"`).
    pub fn is_session_scoped(&self) -> bool {
        self.scope == mare_shared::web_panel::PanelScope::Session.as_str()
    }
}

/// Shell asset provenance metadata surfaced on `initialize.server`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebServerAssetInfo {
    pub commit: Option<String>,
    pub locked_commit: Option<String>,
    pub branch: Option<String>,
    pub local: Option<bool>,
    pub dirty: Option<bool>,
    pub dist_digest: Option<String>,
}

/// Change event emitted when mounted static assets change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebAssetsChange {
    pub revision: u64,
    pub asset_epoch: Option<String>,
    pub plugin: Option<String>,
    pub prefix: Option<String>,
    pub dist_digest: Option<String>,
    pub reason: Option<String>,
}

/// Change event emitted when published panels or panel specs change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebPanelsChange {
    pub revision: u64,
    pub session_id: Option<String>,
    pub reason: Option<String>,
    pub asset_epoch: Option<String>,
}

/// Public listener status snapshot returned by `webserver.get`.
#[derive(Clone, Debug, Default)]
pub struct WebListenerInfo {
    pub running: bool,
    pub url: Option<String>,
    pub ws_url: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub tls: bool,
    pub is_loopback: bool,
    pub trusted_hosts: Vec<String>,
}

/// Incoming HTTP request metadata forwarded to a registered route handler.
#[derive(Clone, Debug, serde::Serialize)]
pub struct WebRouteRequest {
    pub method: String,
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

fn deserialize_string_headers<'de, D>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Option<BTreeMap<String, serde_json::Value>> = serde::Deserialize::deserialize(deserializer)?;
    Ok(raw.unwrap_or_default().into_iter().filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string()))).collect())
}

fn deserialize_body_or_default<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Option<serde_json::Value> = serde::Deserialize::deserialize(deserializer)?;
    Ok(raw.as_ref().and_then(|v| v.as_str()).unwrap_or("").to_string())
}

/// HTTP response returned by a registered route handler.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct WebRouteResponse {
    pub status: u16,
    #[serde(default, deserialize_with = "deserialize_string_headers")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "deserialize_body_or_default")]
    pub body: String,
}

type BoxRouteFuture = Pin<Box<dyn Future<Output = Result<WebRouteResponse, String>>>>;
pub type RouteCallback = Rc<dyn Fn(WebRouteRequest) -> BoxRouteFuture>;

#[derive(Clone)]
pub struct RegisteredRoute {
    pub route_id: String,
    pub method: String,
    pub path: String,
    pub host_id: u64,
    pub owner_session_id: Rc<RefCell<Option<String>>>,
    pub plugin: Option<String>,
    pub handler: RouteCallback,
}

#[derive(Clone, Debug)]
pub struct RegisteredAsset {
    pub asset_id: String,
    pub asset_epoch: String,
    pub prefix: String,
    pub canonical_dir: PathBuf,
    pub logical_dir: String,
    pub index: String,
    pub fallback: Option<String>,
    pub owners: BTreeSet<u64>,
    pub owner_session_id: Rc<RefCell<Option<String>>>,
    pub plugin: Option<String>,
    pub declarative: bool,
    pub dist_digest: Option<String>,
    pub verified_index: Option<Arc<VerifiedAssetIndex>>,
    pub(crate) source_root: Option<PathBuf>,
    pub(crate) authoritative_from_lua: bool,
    pub(crate) authoritative_lua_hash: Option<[u8; 32]>,
    pub(crate) authoritative_def_revision: u64,
    pub(crate) security_panel_entries: BTreeSet<String>,
    pub(crate) declared_panels: Vec<PanelSpecV1>,
    pub panels: Vec<PanelSpecV1>,
    pub content_hash: Option<String>,
    pub content_hash_status: ContentHashStatus,
    pub commit: Option<String>,
    pub locked_commit: Option<String>,
    pub branch: Option<String>,
    pub local: Option<bool>,
    pub dirty: Option<bool>,
    pub source_commit: Option<String>,
    pub release_tag: Option<String>,
    pub provenance_status: ProvenanceStatus,
    pub integrity_error: Option<String>,
}

/// Outcome of resolving a static asset request against registered mounts.
#[derive(Debug)]
pub enum AssetResolve {
    NotMatched,
    MethodNotAllowed,
    BadRequest(&'static str),
    NotFound,
    TooLarge,
    File {
        content_type: &'static str,
        content_length: u64,
        etag: String,
        dist_digest: Option<String>,
        cache_control: &'static str,
        is_panel_entry: bool,
        bytes: bytes::Bytes,
        content_encoding: Option<&'static str>,
        head_only: bool,
    },
}

/// Parameters for [`WebRegistry::register_assets`].
pub struct RegisterAssetsArgs<'a> {
    pub prefix: &'a str,
    pub dir: &'a Path,
    pub root_guard: Option<&'a Path>,
    pub index: Option<&'a str>,
    pub fallback: Option<&'a str>,
    pub host_id: u64,
    pub owner_session_id: Rc<RefCell<Option<String>>>,
    pub plugin: Option<String>,
    pub declarative: bool,
}

impl RegisteredAsset {
    pub(super) fn provenance_info(&self) -> ProvenanceInfo {
        ProvenanceInfo {
            status: self.provenance_status,
            commit: self.commit.clone(),
            locked_commit: self.locked_commit.clone(),
            branch: self.branch.clone(),
            local: self.local,
            dirty: self.dirty,
            source_commit: self.source_commit.clone(),
            release_tag: self.release_tag.clone(),
        }
    }
}
