//! What a child agent sends its parent host: lifecycle events, approvals to answer and rule
//! checks, and the receiving end the parent drains.

use tokio::sync::{mpsc, oneshot};

/// Lifecycle of child agents, sent to the parent host, which emits them as `agent/child-start`
/// and `agent/child-end` (the status plugin reports `working` while any runs, SPEC §5.10).
pub enum ChildEvent {
    /// Confirms that all earlier child lifecycle notifications have reached the parent bus.
    Barrier(oneshot::Sender<()>),
    Start {
        subagent_id: String,
        agent_id: String,
        name: Option<String>,
        label: Option<String>,
        run_id: Option<String>,
        seq: Option<u64>,
        task: Option<String>,
        parent_session: Option<(String, String)>,
    },
    /// A replaceable progress snapshot for one child and parent session.
    Progress { subagent_id: String, parent_session: Option<(String, String)>, progress: serde_json::Value },
    End {
        subagent_id: String,
        agent_id: String,
        name: Option<String>,
        label: Option<String>,
        ok: bool,
        status: String,
        run_id: Option<String>,
        seq: Option<u64>,
        parent_session: Option<(String, String)>,
        text: Option<String>,
        error: Option<String>,
        usage: Option<serde_json::Value>,
    },
    /// An approval the child needs (SPEC §5.9 part six): it bubbles up to the parent, which
    /// answers it through its own approval path (see [`ChildApproval`]).
    Approval(Box<ChildApproval>),
    /// A call the child's own vote allowed with a per-call sandbox: do the parent's rules allow
    /// it too (a shared rule escalates every child, see [`crate::approvals::shared_rule`])?
    RuleCheck(Box<crate::approvals::shared_rule::RuleCheck>),
}

/// A child's `tool/approval` request, forwarded to the parent host. A child has no UI of its own;
/// before this, everything it needed approved was `unavailable` (= denied). The parent answers
/// with the same rules as its own calls: its `tool/approval` listeners (RPC host, plugins), else
/// its interactive dialog, else `unavailable` (headless). Requests are answered one at a time, in
/// arrival order (queued, never dropped). After Claude Code (a sub-agent's permission prompt
/// shows in the main session with the agent's name) and Kimi CLI (`subagents/runner.py` routes a
/// subagent's approval requests to the root session's approval runtime, tagged with the agent).
pub struct ChildApprovalReply {
    pub vote: serde_json::Value,
    pub human_approved: bool,
}

pub struct ChildApproval {
    /// where it comes from: `{agent_id = "agent-3", id = 3, label?, task?, run_id?, phase?}`;
    /// added to the call and info as `origin`
    pub origin: serde_json::Value,
    pub call: serde_json::Value,
    pub info: serde_json::Value,
    pub verdict: serde_json::Value,
    /// the child runs with the parent's permission configuration (no spawn-time
    /// `config.plugins.permissions`): the parent's rules may resolve the request
    pub shares_rules: bool,
    /// whether the child's approval policy requires per-call review (`review_all`)
    pub review_required: bool,
    /// the policy vote the child's `tool/approval` dispatch receives:
    /// `{decision = "allow", grant, amendment?}` | `{decision = "deny", abort?, unavailable?, reason?}`
    pub reply: oneshot::Sender<ChildApprovalReply>,
}

pub struct ChildEventsRx(pub std::sync::Mutex<Option<mpsc::UnboundedReceiver<ChildEvent>>>);
