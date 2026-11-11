//! The three-level ladder and the one-call escalation rules.

use mare_shared::lua::rt_err;

/// Ordered: a wider level compares greater.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    ReadOnly,
    WorkspaceWrite,
    /// `danger-full-access`: no sandbox
    FullAccess,
}

impl Level {
    pub fn parse(s: &str) -> mlua::Result<Self> {
        Ok(match s {
            "read-only" => Self::ReadOnly,
            "workspace-write" => Self::WorkspaceWrite,
            "danger-full-access" | "full-access" => Self::FullAccess,
            _ => {
                return Err(rt_err(format!(
                    "sandbox: unknown level `{s}` (read-only|workspace-write|danger-full-access)"
                )));
            }
        })
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::FullAccess => "danger-full-access",
        }
    }
    /// The model-facing denial marker (dsh's vocabulary), identical for bash and file tools.
    pub fn marker(self) -> String {
        format!("[sandbox: file access denied under {} mode]", self.as_str())
    }
}

/// Outcome of an escalation request (`sandbox_permissions` + `justification`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Escalation {
    pub level: Level,
    /// false when the request repeats the current level (passes without asking)
    pub needs_approval: bool,
}

/// Judge a one-call escalation (dsh's `approveEscalation` rules, minus the asking — that's the
/// permissions plugin's job): the arguments travel together, the justification is a non-empty
/// sentence, repeating the current level passes, only strictly wider levels may be requested
/// (they need the user's approval and apply to that one call only).
pub fn escalate(current: Level, requested: Option<&str>, justification: Option<&str>) -> Result<Escalation, String> {
    let (req, why) = match (requested, justification) {
        (None, None) => return Ok(Escalation { level: current, needs_approval: false }),
        (Some(_), None) => return Err("invalid escalation: sandbox_permissions requires a justification".into()),
        (None, Some(_)) => {
            return Err("invalid escalation: justification is only valid together with sandbox_permissions".into());
        }
        (Some(r), Some(j)) => (r, j),
    };
    if why.trim().is_empty() {
        return Err("invalid justification: expected a non-empty sentence".into());
    }
    let level = Level::parse(req).map_err(|e| e.to_string())?;
    if level == current {
        return Ok(Escalation { level, needs_approval: false });
    }
    if level < current {
        return Err(format!(
            "invalid escalation: \"{}\" is not strictly wider than this call's current \"{}\" mode",
            level.as_str(),
            current.as_str()
        ));
    }
    Ok(Escalation { level, needs_approval: true })
}
