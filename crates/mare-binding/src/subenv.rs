//! The environment every child process starts from (SPEC §3.6 part two.6), translated from dsh
//! `subprocess/subprocess/src/index.ts` (`SENSITIVE_ENV_PATTERN`, `scrubbedParentEnv`; MIT — see
//! THIRD_PARTY_NOTICES.md): the parent's environment minus credential-shaped names
//! (`/KEY|PASSWORD|SECRET|TOKEN/i`) and minus mare's own `MARE_*` names, so harness identity and
//! secrets never leak implicitly. Variables a caller passes explicitly merge *after* this scrub,
//! so a deliberately forwarded credential still works. One function for every spawner (proc, job,
//! pty, and later MCP servers and sub-agents) keeps the rule in one place.

use std::ffi::OsString;

/// Credential-shaped variable name (dsh `SENSITIVE_ENV_PATTERN`, case-insensitive substring).
pub fn is_sensitive(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    ["KEY", "PASSWORD", "SECRET", "TOKEN"].iter().any(|p| up.contains(p))
}

/// Adjustments from configuration (`[plugins.tools] env = { include, exclude }`, mechanism after
/// Codex `shell_environment.rs`): `include` keeps a name the scrub would drop, `exclude` drops one
/// it would keep. Names compare case-insensitively (Windows environment names are).
#[derive(Debug, Default, Clone)]
pub struct EnvPolicy {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

impl EnvPolicy {
    fn has(list: &[String], name: &str) -> bool {
        list.iter().any(|n| n.eq_ignore_ascii_case(name))
    }

    /// Whether the parent's variable `name` reaches a child.
    pub fn keeps(&self, name: &str) -> bool {
        if Self::has(&self.exclude, name) {
            return false;
        }
        if Self::has(&self.include, name) {
            return true;
        }
        !(is_sensitive(name) || name.to_ascii_uppercase().starts_with("MARE_"))
    }
}

/// The scrubbed parent environment (dsh `scrubbedParentEnv`).
pub fn scrubbed_parent_env(policy: &EnvPolicy) -> Vec<(OsString, OsString)> {
    let mut out: Vec<(OsString, OsString)> =
        std::env::vars_os().filter(|(k, _)| policy.keeps(&k.to_string_lossy())).collect();
    // with a proxy configured, children also get the loopback NO_PROXY defaults (dsh
    // proxyEnvironmentForChild, Codex default NO_PROXY); explicit variables merge after this
    let lookup =
        |k: &str| out.iter().find(|(n, _)| n.to_string_lossy() == k).map(|(_, v)| v.to_string_lossy().into_owned());
    let overlay = super::proxyenv::child_overlay(&lookup);
    out.extend(overlay.into_iter().map(|(k, v)| (OsString::from(k), OsString::from(v))));
    out
}

/// Read `env_include` / `env_exclude` from spawn options.
pub fn policy_from(t: &mlua::Table) -> mlua::Result<EnvPolicy> {
    Ok(EnvPolicy {
        include: t.get::<Option<Vec<String>>>("env_include")?.unwrap_or_default(),
        exclude: t.get::<Option<Vec<String>>>("env_exclude")?.unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_shaped_and_mare_names_are_dropped_unless_included() {
        let p = EnvPolicy::default();
        for n in ["OPENAI_API_KEY", "github_token", "DB_PASSWORD", "AWS_SECRET_ACCESS_KEY", "MARE_HOME"] {
            assert!(!p.keeps(n), "{n} should be scrubbed");
        }
        for n in ["PATH", "HOME", "LANG", "HTTPS_PROXY", "SSH_AUTH_SOCK"] {
            assert!(p.keeps(n), "{n} should be kept");
        }
        let p = EnvPolicy { include: vec!["GH_TOKEN".into()], exclude: vec!["http_proxy".into()] };
        assert!(p.keeps("GH_TOKEN"));
        assert!(!p.keeps("HTTP_PROXY"));
    }
}
