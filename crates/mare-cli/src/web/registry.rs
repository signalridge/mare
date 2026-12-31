//! Running host webserver listener metadata files (`<state>/web/<pid>-<instance>.json`)
//! and the `mare web url` CLI command.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum WebTokenKind {
    RuntimeFile,
    Static,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct WebListenerRecord {
    pub(super) pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) start_time: Option<u64>,
    pub(super) instance_id: u64,
    pub(super) url: String,
    pub(super) ws_url: String,
    pub(super) tls: bool,
    pub(super) token_source: WebTokenKind,
}

pub(super) fn display_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some_and(|v4| v4.is_unspecified()) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        other => other,
    }
}

pub(super) fn display_addr(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(display_ip(addr.ip()), addr.port())
}

pub(super) fn parse_listener_url(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || (parsed.path() != "/" && !parsed.path().is_empty())
    {
        return None;
    }
    let port = parsed.port_or_known_default().filter(|p| *p != 0)?;
    match parsed.host()? {
        url::Host::Ipv4(v4) => Some(format!("{scheme}://{}", SocketAddr::new(display_ip(IpAddr::V4(v4)), port))),
        url::Host::Ipv6(v6) => Some(format!("{scheme}://{}", SocketAddr::new(display_ip(IpAddr::V6(v6)), port))),
        url::Host::Domain(host) => Some(format!("{scheme}://{host}:{port}")),
    }
}

fn ensure_private_web_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => mare_shared::private::create_dir_all(dir)?,
        Ok(_) => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is not a real directory", dir.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    if mare_shared::private::check(dir).is_err() {
        mare_shared::private::restrict(dir)?;
    }
    Ok(())
}

pub(super) fn web_listener_record_path(pid: u32, instance_id: u64) -> PathBuf {
    mare_shared::paths::web_listeners_dir().join(format!("{pid}-{instance_id}.json"))
}

pub(super) fn write_listener_record(path: &Path, record: &WebListenerRecord) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_private_web_dir(parent)?;
    }
    let bytes = serde_json::to_vec(record).map_err(std::io::Error::other)?;
    mare_shared::paths::write_atomic(path, &bytes, mare_shared::paths::WriteMode::Private)
}

pub(super) fn remove_listener_record(path: &Path, expected_instance_id: u64) {
    let Ok(raw) = std::fs::read_to_string(path) else { return };
    let Ok(rec) = serde_json::from_str::<WebListenerRecord>(&raw) else { return };
    if rec.pid == std::process::id() && rec.instance_id == expected_instance_id {
        let _ = std::fs::remove_file(path);
    }
}

fn scan_live_listener_records() -> Result<Vec<(PathBuf, WebListenerRecord)>, String> {
    let dir = mare_shared::paths::web_listeners_dir();
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(format!("listener directory {} is not a real directory", dir.display()));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot stat listener directory {}: {e}", dir.display())),
    }
    let rd = std::fs::read_dir(&dir).map_err(|e| format!("cannot read listener directory {}: {e}", dir.display()))?;
    let mut live = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else { continue };
        let Ok(rec) = serde_json::from_str::<WebListenerRecord>(&raw) else {
            let _ = std::fs::remove_file(&path);
            continue;
        };
        if !mare_binding::peers::alive_with_start_time(rec.pid, rec.start_time) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        live.push((path, rec));
    }
    live.sort_by_key(|(_, rec)| (rec.pid, rec.instance_id));
    Ok(live)
}

/// Print the authenticated `?token=` login URL(s) for currently running host webserver listener(s),
/// or exit non-zero when no valid live listener is active.
pub(crate) async fn web_url_cli() -> anyhow::Result<i32> {
    let live = match scan_live_listener_records() {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("mare web url: {msg}");
            return Ok(1);
        }
    };
    if live.is_empty() {
        eprintln!("mare web url: no running host webserver found");
        return Ok(1);
    }

    let needs_runtime_token = live.iter().any(|(_, rec)| rec.token_source == WebTokenKind::RuntimeFile);
    let runtime_token = if needs_runtime_token {
        let token_path = mare_shared::paths::host_token_file();
        match std::fs::read_to_string(&token_path) {
            Ok(raw_tok) if !raw_tok.trim().is_empty() => Some(raw_tok.trim().to_string()),
            Ok(_) => {
                eprintln!("mare web url: host token file {} is empty", token_path.display());
                return Ok(1);
            }
            Err(e) => {
                eprintln!("mare web url: cannot read host token file {}: {e}", token_path.display());
                return Ok(1);
            }
        }
    } else {
        None
    };

    let mut urls = Vec::new();
    let mut static_urls = Vec::new();
    for (path, rec) in live {
        let Some(base) = parse_listener_url(&rec.url) else {
            eprintln!("mare web url: ignoring invalid listener URL in {}", path.display());
            continue;
        };
        match rec.token_source {
            WebTokenKind::Static => {
                static_urls.push(format!("{base}/ui/"));
            }
            WebTokenKind::RuntimeFile => {
                let Some(token) = runtime_token.as_deref() else { continue };
                urls.push(format!("{base}/ui/?token={token}"));
            }
        }
    }

    if !urls.is_empty() {
        for url in urls {
            crate::signals::write_stdout_line(&url)?;
        }
        return Ok(0);
    }
    if !static_urls.is_empty() {
        for url in static_urls {
            eprintln!(
                "mare web url: listener at {url} uses a static webserver.token not stored in the host token file; append ?token=<token>"
            );
        }
        return Ok(1);
    }
    eprintln!("mare web url: no valid running host webserver found");
    Ok(1)
}
