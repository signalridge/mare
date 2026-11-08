//! Headless mode: `mare -p "prompt"` prints the final text; `--json` streams the public event
//! contract (`mare_protocol::headless`): a `session` record first, the public agent events one
//! per line (pi json mode / Codex `exec --json`), `turn.failed` on failure and `settled` last.
//! Internal plugin events are not forwarded.

use std::io::Write;
use std::sync::Arc;

use anyhow::Result;
use mare_protocol::headless;
use serde_json::{Value, json};

use mare_host::Host;

fn write_line(kind: &str, data: Value) {
    let line = json!({ "type": kind, "data": data });
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// The `session` record: id and file of the session the run writes (what `mare -r` takes).
async fn session_record(host: &Host) -> headless::SessionRecord {
    let mut rec = headless::SessionRecord { cwd: host.cwd().to_string_lossy().into_owned(), ..Default::default() };
    if let Some(s) = host.service_table("session")
        && let Ok(info) = s.get::<mlua::Function>("info")
        && let Ok(mlua::Value::Table(t)) = info.call_async::<mlua::Value>((s, mlua::Value::Nil)).await
    {
        rec.id = t.get::<Option<String>>("id").ok().flatten();
        rec.path = t.get::<Option<String>>("path").ok().flatten();
        rec.ephemeral = t.get::<Option<bool>>("ephemeral").ok().flatten().unwrap_or(false);
    }
    rec.model = host.state().await.get("model").and_then(|m| m.as_str()).map(str::to_string);
    rec
}

/// extra public event names from the `public_events` option (SPEC §1 "能增补")
pub(crate) fn public_extra(host: &Host) -> Vec<String> {
    host.kernel
        .config()
        .get("public_events")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// How a headless run ended (SPEC §5.1 exit codes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Completed,
    Error,
    ApprovalUnavailable,
    MaxTurns,
    Timeout,
    Interrupted,
}

impl Outcome {
    pub fn code(self) -> i32 {
        match self {
            Self::Completed => 0,
            Self::Error => 1,
            Self::ApprovalUnavailable => 3,
            Self::MaxTurns | Self::Timeout => 4,
            Self::Interrupted => 130,
        }
    }
    pub fn reason(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Error => "error",
            Self::ApprovalUnavailable => "approval_unavailable",
            Self::MaxTurns => "max_turns",
            Self::Timeout => "timeout",
            Self::Interrupted => "interrupted",
        }
    }
}

/// Settled line for a run that never started (bad arguments or configuration): exit code 2.
pub fn usage_error(json: bool, msg: &str) -> i32 {
    if json {
        let s = headless::Settled {
            error: Some(msg.to_string()),
            exit_code: 2,
            reason: "usage".into(),
            ..Default::default()
        };
        write_line("turn.failed", json!({ "error": msg }));
        write_line("settled", serde_json::to_value(&s).unwrap_or_default());
    }
    eprintln!("mare: {msg}");
    2
}

/// `--timeout` values: `90`, `90s`, `5m`, `1h`, `1500ms`.
pub fn parse_duration(s: &str) -> Result<std::time::Duration, String> {
    let s = s.trim();
    let (num, mul_ms) = if let Some(n) = s.strip_suffix("ms") {
        (n, 1u64)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1000)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60_000)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3_600_000)
    } else {
        (s, 1000)
    };
    let n: f64 = num.trim().parse().map_err(|_| format!("invalid duration {s:?} (e.g. 90s, 5m, 1h)"))?;
    if !n.is_finite() || n <= 0.0 {
        return Err(format!("invalid duration {s:?}"));
    }
    Ok(std::time::Duration::from_millis((n * mul_ms as f64) as u64))
}

pub async fn run(host: Arc<Host>, prompt: String, json: bool, timeout: Option<std::time::Duration>) -> Result<i32> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    if json {
        write_line("session", serde_json::to_value(session_record(&host).await)?);
    }
    // always tapped: approvals nobody could answer decide exit code 3 in text mode too
    host.kernel.add_tap(tx);
    let extra = public_extra(&host);
    let mut approval_unavailable = false;
    let mut print = |ev: mare_kernel::TapEvent| {
        if ev.name == "tool/approval-result"
            && ev.payload.get("decision").and_then(|d| d.as_str()) == Some("unavailable")
        {
            approval_unavailable = true;
        }
        if json && headless::is_public_with(&ev.name, &extra) {
            write_line(&ev.name, ev.payload);
        }
    };
    let mut forced: Option<Outcome> = None;
    let res = {
        // empty prompt + -c: continue the interrupted turn instead of starting a new one
        let fut = async {
            if prompt.trim().is_empty() { host.continue_turn().await } else { host.prompt(&prompt, json!({})).await }
        };
        tokio::pin!(fut);
        let term = crate::signals::terminate();
        tokio::pin!(term);
        let deadline = async {
            match timeout {
                Some(d) => tokio::time::sleep(d).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(deadline);
        // SIGINT (SPEC §8.1 part three): the first cancels the turn (it then ends as aborted),
        // a second one exits right away
        let mut interrupts = 0u32;
        loop {
            tokio::select! {
                Some(ev) = rx.recv() => print(ev),
                r = &mut fut => break r,
                _ = tokio::signal::ctrl_c() => {
                    interrupts += 1;
                    forced = Some(Outcome::Interrupted);
                    if interrupts == 1 {
                        eprintln!("mare: interrupted — cancelling the turn (interrupt again to exit)");
                        let _ = host.abort().await;
                    } else {
                        break Err(anyhow::anyhow!("interrupted"));
                    }
                }
                // --timeout: cancel the turn like an interrupt, then report exit code 4
                _ = &mut deadline, if forced.is_none() => {
                    forced = Some(Outcome::Timeout);
                    eprintln!("mare: --timeout reached — cancelling the turn");
                    let _ = host.abort().await;
                }
                // SIGTERM/SIGHUP: stop the turn, then shut down normally (plugins get app/shutdown)
                _ = &mut term => {
                    let _ = host.abort().await;
                    break Err(anyhow::anyhow!("terminated by signal"));
                }
            }
        }
    };
    while let Ok(ev) = rx.try_recv() {
        print(ev);
    }
    host.shutdown().await;
    while let Ok(ev) = rx.try_recv() {
        print(ev);
    }
    drop(host);
    let (mut settled, outcome) = match &res {
        Ok(v) => {
            let error = v.get("error").and_then(|e| e.as_str()).map(str::to_string);
            let kind = v.get("error_kind").and_then(|e| e.as_str());
            let text = v.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
            let outcome = match (forced, kind, &error) {
                (Some(f), _, _) => f,
                (None, Some("max_turns"), _) => Outcome::MaxTurns,
                (None, _, Some(_)) if approval_unavailable => Outcome::ApprovalUnavailable,
                (None, _, Some(_)) => Outcome::Error,
                (None, _, None) if approval_unavailable => Outcome::ApprovalUnavailable,
                (None, _, None) => Outcome::Completed,
            };
            (headless::Settled { text, usage: v.get("usage").cloned(), error, ..Default::default() }, outcome)
        }
        Err(e) => (
            headless::Settled { error: Some(format!("{e:#}")), ..Default::default() },
            forced.unwrap_or(Outcome::Error),
        ),
    };
    if settled.error.is_none() && outcome == Outcome::ApprovalUnavailable {
        settled.error = Some("an approval was needed and nobody could answer (denied)".into());
    }
    settled.exit_code = outcome.code();
    settled.reason = outcome.reason().into();
    if json {
        if let Some(e) = &settled.error {
            write_line("turn.failed", serde_json::to_value(headless::TurnFailed { error: e.clone() })?);
        }
        write_line("settled", serde_json::to_value(&settled)?);
    } else if res.is_ok() {
        println!("{}", settled.text);
    }
    if let Some(e) = &settled.error {
        eprintln!("mare: {e}");
    }
    Ok(settled.exit_code)
}
