//! Network authorization shared by every way a tool call reaches the network (SPEC §3.6 part
//! 2.5): `mare.http`, the sandbox proxy ([`crate::netproxy`]) and `mare.net`. One decision per
//! hop — host rules (wildcards, deny list, approval of allow-list misses), then DNS, then a
//! private/loopback check on every resolved address — and the caller connects to the addresses
//! that passed (pinning; no second resolution an attacker could rebind). Proxy environment
//! variables are only a convenience on top of this, never the restriction itself.
//! Host rules and the non-public ranges are adapted from Codex `codex-rs/network-proxy`
//! (`policy.rs`, Apache-2.0 — see THIRD_PARTY_NOTICES.md).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::RwLock;

use mlua::{Lua, Table};

/// Test/debug resolver override: `name -> addresses` (consulted before the system resolver).
static RESOLVER: RwLock<Option<HashMap<String, Vec<IpAddr>>>> = RwLock::new(None);

/// Replace the resolver override (tests: map a fake name to a local server to observe pinning
/// and the private-address check without real DNS). `None` restores the system resolver.
#[doc(hidden)]
pub fn set_resolver_override(map: Option<HashMap<String, Vec<IpAddr>>>) {
    if let Ok(mut g) = RESOLVER.write() {
        *g = map.map(|m| m.into_iter().map(|(k, v)| (normalize_host(&k), v)).collect());
    }
}

async fn lookup(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let over = RESOLVER.read().ok().and_then(|g| g.as_ref().and_then(|m| m.get(host).cloned()));
    if let Some(ips) = over {
        return Ok(ips.into_iter().map(|ip| SocketAddr::new(ip, port)).collect());
    }
    tokio::net::lookup_host((host, port)).await.map(|a| a.collect()).map_err(|e| format!("resolve {host}: {e}"))
}

/// A sandboxed process wants a host that the allow list doesn't cover: ask whoever approves
/// network access (SPEC §5.9 network approval, Codex `network_approval.rs`). The host installs
/// the receiving end ([`set_approver`]) and answers `true` (allowed) / `false`.
pub struct NetAsk {
    pub host: String,
    pub port: u16,
    pub reply: tokio::sync::oneshot::Sender<bool>,
}

/// Per-session network approver handle, stored in the originating session's Lua `app_data`
/// and explicitly delegated to child agents or captured by tool invocations.
#[derive(Clone)]
pub struct NetApprover(tokio::sync::mpsc::UnboundedSender<NetAsk>);

impl NetApprover {
    pub fn new(tx: tokio::sync::mpsc::UnboundedSender<NetAsk>) -> Self {
        Self(tx)
    }
}

/// Install (or remove) the network approver for `lua`'s session/runtime. Without one, hosts
/// outside the allow list are refused.
pub fn set_approver(lua: &Lua, approver: Option<NetApprover>) {
    match approver {
        Some(a) => {
            lua.set_app_data(a);
        }
        None => {
            let _ = lua.remove_app_data::<NetApprover>();
        }
    }
}

/// Read the network approver bound to `lua`'s session/runtime, if any.
pub fn approver(lua: &Lua) -> Option<NetApprover> {
    lua.app_data_ref::<NetApprover>().map(|a| a.clone())
}

/// Ask `approver` about `host:port`; `false` when there is none or it doesn't answer.
async fn ask_approver(approver: Option<&NetApprover>, host: &str, port: u16) -> bool {
    let Some(approver) = approver else { return false };
    let (reply, rx) = tokio::sync::oneshot::channel();
    if approver.0.send(NetAsk { host: host.to_string(), port, reply }).is_err() {
        return false;
    }
    rx.await.unwrap_or(false)
}

/// What the network rules guarantee, said plainly (SPEC §3.6 part two.5; shown by `mare doctor`
/// and `/permission caps`). After Codex network-proxy: no TLS termination, no SNI inspection.
pub const GUARANTEE: &str = "domain rules limit the connection target (proxy CONNECT/SOCKS host, its resolved \
addresses — never local/private unless allowed — and the address actually connected to); they do not \
limit the application-level name inside a pass-through HTTPS tunnel (no TLS termination, no SNI check)";

#[derive(Clone, Debug, Default)]
pub struct NetPolicy {
    allow: Vec<String>,
    deny: Vec<String>,
    default_allow: bool,
    allow_local: bool,
}

pub(crate) fn normalize_host(h: &str) -> String {
    let h = h.trim();
    let h = h.strip_prefix('[').and_then(|x| x.split(']').next()).unwrap_or(h);
    h.trim_end_matches('.').to_ascii_lowercase()
}

/// `example.com` exact; `*.example.com` subdomains only; `**.example.com` apex + subdomains.
fn matches(pattern: &str, host: &str) -> bool {
    if let Some(d) = pattern.strip_prefix("**.") {
        host == d || host.ends_with(&format!(".{d}"))
    } else if let Some(d) = pattern.strip_prefix("*.") {
        host.ends_with(&format!(".{d}"))
    } else {
        host == pattern
    }
}

fn validate(pattern: &str) -> Result<String, String> {
    let p = normalize_host(pattern);
    let core = p.trim_start_matches("**.").trim_start_matches("*.");
    if p.is_empty() || core.is_empty() || core.contains('*') || p == "*" || p == "**" {
        return Err(format!("invalid domain pattern `{pattern}` (a bare `*` is not allowed; use `*.example.com`)"));
    }
    Ok(p)
}

pub fn is_non_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => non_public_v4(v4),
        IpAddr::V6(v6) => {
            // mapped (`::ffff:a.b.c.d`) and IPv4-compatible (`::a.b.c.d`) addresses both reach
            // the IPv4 host (Codex network-proxy policy.rs:84 uses to_ipv4)
            if let Some(v4) = v6.to_ipv4() {
                return non_public_v4(v4) || v6.is_loopback() || v6.is_unspecified();
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
        }
    }
}

fn non_public_v4(ip: Ipv4Addr) -> bool {
    let cidr = |base: [u8; 4], prefix: u32| {
        let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
        (u32::from(ip) & mask) == (u32::from(Ipv4Addr::from(base)) & mask)
    };
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || cidr([0, 0, 0, 0], 8)
        || cidr([100, 64, 0, 0], 10)
        || cidr([192, 0, 0, 0], 24)
        || cidr([192, 0, 2, 0], 24)
        || cidr([198, 18, 0, 0], 15)
        || cidr([198, 51, 100, 0], 24)
        || cidr([203, 0, 113, 0], 24)
        || cidr([240, 0, 0, 0], 4)
}

impl NetPolicy {
    pub fn deny_all() -> Self {
        Self::default()
    }

    /// Intersection (SPEC §5.9 part one, Codex `policy_transforms.rs`): a host passes the
    /// result only if it passes both. Deny lists are unioned, `allow_local` / `default = allow`
    /// need both; an allow pattern is kept when the other side's allow list covers it — patterns
    /// with no counterpart are dropped (an empty result blocks the network).
    pub fn intersect(&self, o: &Self) -> Self {
        let covers = |q: &str, p: &str| -> bool {
            // pattern q admits every host pattern p admits
            if q == p {
                return true;
            }
            let core = |x: &str| x.trim_start_matches("**.").trim_start_matches("*.").to_string();
            match (q.strip_prefix("**."), q.strip_prefix("*.")) {
                (Some(d), _) => {
                    let c = core(p);
                    c == d || c.ends_with(&format!(".{d}"))
                }
                (None, Some(d)) => {
                    let c = core(p);
                    // `*.d` admits strict subdomains only
                    (!p.starts_with("**.") || c != d)
                        && (c.ends_with(&format!(".{d}")) || (p.starts_with("*.") && c == d))
                }
                _ => false,
            }
        };
        let side = |a: &Self, b: &Self| -> Vec<String> {
            if b.default_allow {
                return a.allow.clone();
            }
            a.allow.iter().filter(|p| b.allow.iter().any(|q| covers(q, p))).cloned().collect()
        };
        let default_allow = self.default_allow && o.default_allow;
        let mut allow = if default_allow { vec![] } else { side(self, o) };
        if !default_allow {
            allow.extend(side(o, self));
            allow.sort();
            allow.dedup();
        }
        let mut deny = self.deny.clone();
        deny.extend(o.deny.iter().cloned());
        deny.sort();
        deny.dedup();
        Self { allow, deny, default_allow, allow_local: self.allow_local && o.allow_local }
    }

    pub fn is_deny_all(&self) -> bool {
        !self.default_allow && self.allow.is_empty()
    }

    pub fn from_lua(t: &Table) -> Result<Self, String> {
        let list = |k: &str| -> Result<Vec<String>, String> {
            t.get::<Option<Vec<String>>>(k)
                .map_err(|e| e.to_string())?
                .unwrap_or_default()
                .iter()
                .map(|p| validate(p))
                .collect()
        };
        let default = t.get::<Option<String>>("default").map_err(|e| e.to_string())?;
        let default_allow = match default.as_deref() {
            None | Some("deny") => false,
            Some("allow") => true,
            Some(o) => return Err(format!("default must be \"allow\" or \"deny\", got `{o}`")),
        };
        Ok(Self {
            allow: list("allow")?,
            deny: list("deny")?,
            default_allow,
            allow_local: t.get::<Option<bool>>("allow_local").map_err(|e| e.to_string())?.unwrap_or(false),
        })
    }

    pub fn to_lua(&self, lua: &Lua) -> mlua::Result<Table> {
        let t = lua.create_table()?;
        t.set("allow", self.allow.clone())?;
        t.set("deny", self.deny.clone())?;
        t.set("default", if self.default_allow { "allow" } else { "deny" })?;
        t.set("allow_local", self.allow_local)?;
        Ok(t)
    }

    /// Name-only decision (no DNS): `Err(reason)` when refused.
    pub fn check_host(&self, host: &str) -> Result<(), String> {
        let h = normalize_host(host);
        if self.deny.iter().any(|p| matches(p, &h)) {
            return Err(format!("{h} is in the network deny list"));
        }
        if let Ok(ip) = h.parse::<IpAddr>()
            && is_non_public(ip)
            && !self.allow_local
        {
            return Err(format!("{h} is a local/private address (set allow_local = true)"));
        }
        if h == "localhost" && !self.allow_local {
            return Err("localhost is blocked (set allow_local = true)".into());
        }
        if self.default_allow || self.allow.iter().any(|p| matches(p, &h)) {
            Ok(())
        } else {
            Err(format!("{h} is not in the network allow list"))
        }
    }

    /// Refused only because the allow list doesn't cover it (approvable).
    fn not_listed(&self, host: &str) -> bool {
        let h = normalize_host(host);
        let local = h == "localhost" || h.parse::<IpAddr>().is_ok_and(is_non_public);
        !self.default_allow
            && !local
            && !self.deny.iter().any(|p| matches(p, &h))
            && !self.allow.iter().any(|p| matches(p, &h))
    }

    /// Full decision for one connection (one hop): name rules (an allow-list miss may be
    /// approved), then the resolved addresses — a public name that resolves to a private address
    /// is still local (DNS rebinding / SSRF). Returns the addresses that passed: callers connect
    /// to exactly these (pinning), never re-resolve.
    pub async fn authorize(
        &self,
        host: &str,
        port: u16,
        approver: Option<&NetApprover>,
    ) -> Result<Vec<SocketAddr>, String> {
        if let Err(e) = self.check_host(host) {
            // only an allow-list miss can be approved; deny-listed and local hosts stay refused
            if !(self.not_listed(host) && ask_approver(approver, &normalize_host(host), port).await) {
                return Err(e);
            }
        }
        let h = normalize_host(host);
        let addrs = lookup(&h, port).await?;
        if addrs.is_empty() {
            return Err(format!("resolve {h}: no addresses"));
        }
        if !self.allow_local && addrs.iter().any(|a| is_non_public(a.ip())) {
            return Err(format!("{h} resolves to a local/private address (set allow_local = true)"));
        }
        Ok(addrs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pol(allow: &[&str], local: bool) -> NetPolicy {
        NetPolicy {
            allow: allow.iter().map(|p| validate(p).unwrap()).collect(),
            deny: vec![validate("bad.example.com").unwrap()],
            default_allow: false,
            allow_local: local,
        }
    }

    #[test]
    fn host_rules() {
        let p = pol(&["github.com", "*.crates.io", "**.npmjs.org"], false);
        assert!(p.check_host("GitHub.com.").is_ok());
        assert!(p.check_host("api.github.com").is_err());
        assert!(p.check_host("static.crates.io").is_ok());
        assert!(p.check_host("crates.io").is_err());
        assert!(p.check_host("npmjs.org").is_ok() && p.check_host("registry.npmjs.org").is_ok());
        assert!(p.check_host("127.0.0.1").is_err() && p.check_host("localhost").is_err());
        assert!(p.check_host("10.1.2.3").is_err());
        assert!(pol(&["*.example.com"], false).check_host("bad.example.com").is_err());
        assert!(validate("*").is_err() && validate("**").is_err() && validate("*.").is_err());
        let open = NetPolicy { default_allow: true, allow_local: true, ..Default::default() };
        assert!(open.check_host("127.0.0.1").is_ok());
    }

    #[tokio::test]
    async fn resolved_private_addresses_are_refused_and_addresses_pinned() {
        set_resolver_override(Some(HashMap::from([
            ("rebind.test".to_string(), vec!["127.0.0.1".parse().unwrap()]),
            ("public.test".to_string(), vec!["93.184.216.34".parse().unwrap()]),
        ])));
        let p = pol(&["rebind.test", "public.test"], false);
        // a listed public name that resolves to loopback is still local (DNS rebinding)
        let e = p.authorize("rebind.test", 80, None).await.unwrap_err();
        assert!(e.contains("resolves to a local/private address"), "{e}");
        // the addresses returned are the ones checked: the caller connects to exactly these
        assert_eq!(p.authorize("public.test", 443, None).await.unwrap(), vec!["93.184.216.34:443".parse().unwrap()]);
        // allow_local opts in
        assert_eq!(pol(&["rebind.test"], true).authorize("rebind.test", 80, None).await.unwrap().len(), 1);
        set_resolver_override(None);
    }
}

#[cfg(test)]
mod v6_tests {
    #[test]
    fn ipv4_compatible_and_mapped_v6_loopback_are_non_public() {
        for a in ["::127.0.0.1", "::ffff:127.0.0.1", "::10.0.0.1", "::1", "::"] {
            assert!(super::is_non_public(a.parse().unwrap()), "{a}");
        }
        assert!(!super::is_non_public("2606:4700::1111".parse().unwrap()));
    }
}
