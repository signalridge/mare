//! Per-turn plumbing shared by the ACP protocol thread and the session actors: turn
//! cancellation, update forwarding, and the close-until-confirmed state.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value as J;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::helpers::to_update;

/// How long a finished turn may take to hand its queued updates to the client.
pub(super) const PROMPT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// `session/cancel` state, shared with the protocol thread. One token per *live* session:
/// a prompt takes the session's current token when the protocol thread accepts it, and a
/// cancel fires that token and installs a fresh one. So a cancel covers every prompt accepted
/// before it — including one still queued, not yet started — and never a later one; cancels
/// for unknown sessions are ignored and repeated cancels cost one swap each (no queue, no task).
#[derive(Clone, Default)]
pub(super) struct TurnCancels(Arc<Mutex<HashMap<String, CancellationToken>>>);

impl TurnCancels {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, CancellationToken>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A session became live (new / resumed).
    pub(super) fn open(&self, session: &str) {
        self.map().insert(session.to_string(), CancellationToken::new());
    }

    /// A session is closing: its prompts end, later cancels for it are ignored.
    pub(super) fn close(&self, session: &str) {
        if let Some(token) = self.map().remove(session) {
            token.cancel();
        }
    }

    /// The token a prompt accepted now belongs to (`None`: the session is not live).
    pub(super) fn current(&self, session: &str) -> Option<CancellationToken> {
        self.map().get(session).cloned()
    }

    /// `session/cancel`: ends every prompt accepted so far. Returns whether the session is live.
    pub(super) fn cancel(&self, session: &str) -> bool {
        match self.map().get_mut(session) {
            Some(token) => {
                std::mem::replace(token, CancellationToken::new()).cancel();
                true
            }
            None => false,
        }
    }
}

pub(super) fn spawn_prompt_forwarder(
    mut cursor: mare_kernel::EventCursor,
    updates: mpsc::Sender<J>,
    stop_tap: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let forward = |rec: mare_kernel::CursorRecord| -> Option<J> {
            match rec {
                mare_kernel::CursorRecord::Event { event, selected } if selected => {
                    to_update(&event.name, &event.payload)
                }
                mare_kernel::CursorRecord::Event { .. } => None,
                mare_kernel::CursorRecord::Lagged { from_seq, to_seq } => {
                    tracing::warn!(from_seq, to_seq, "acp cursor lagged behind event log");
                    None
                }
                mare_kernel::CursorRecord::Dropped { count } => {
                    tracing::warn!(count, "acp cursor dropped events under backpressure");
                    None
                }
            }
        };
        loop {
            tokio::select! {
                biased;
                rec = cursor.recv() => {
                    let Some(rec) = rec else { break; };
                    if let Some(u) = forward(rec)
                        && updates.send(u).await.is_err()
                    {
                        break;
                    }
                }
                _ = stop_tap.cancelled() => {
                    while let Ok(Some(rec)) = cursor.try_recv() {
                        if let Some(u) = forward(rec)
                            && updates.send(u).await.is_err()
                        {
                            break;
                        }
                    }
                    break;
                }
            }
        }
    })
}

/// Close the tap and wait for every queued update to reach the client. An update queue that
/// stays full past `limit`, or a forwarder that failed, is an error: the turn's reply must not
/// claim success over updates the client never got.
pub(super) async fn drain_prompt_forwarder(
    stop_tap: &CancellationToken,
    mut fwd: tokio::task::JoinHandle<()>,
    limit: Duration,
) -> Result<(), String> {
    stop_tap.cancel();
    match tokio::time::timeout(limit, &mut fwd).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("the update forwarder failed: {e}")),
        Err(_) => {
            fwd.abort();
            Err(format!("updates were not delivered within {} ms; the turn's output is incomplete", limit.as_millis()))
        }
    }
}

/// Outcome of one close attempt: `Ok` when every task and process tree confirmed its stop.
pub(super) type CloseAttempt = Result<(), String>;

/// Close a session until its stop is confirmed. The first attempt answers the client (success,
/// or `stop_unconfirmed`); after an unconfirmed first attempt the session stays "closing" and
/// is retried until a later attempt confirms, and only then is it released (`done`), so a
/// later close, resume or list sees it as gone.
pub(super) async fn close_until_confirmed<F, Fut>(
    mut attempt: F,
    answer: impl FnOnce(CloseAttempt),
    done: impl FnOnce(),
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = CloseAttempt>,
{
    let first = attempt().await;
    let confirmed = first.is_ok();
    answer(first);
    if !confirmed {
        // each attempt runs the full shutdown sequence, which already waits its grace periods
        while attempt().await.is_err() {}
    }
    done();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn push_text_event(log: &mare_kernel::EventLog, i: usize) {
        log.admit_json(
            "item/delta",
            json!({ "turn_id": "t-1", "item_id": "it-1", "kind": "text", "delta": format!("chunk-{i}"), "offset": i }),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn prompt_forwarder_drains_all_updates_when_update_queue_is_full() {
        let log = mare_kernel::EventLog::new();
        let cursor = log.open_cursor(std::sync::Arc::new(|_| Some(true)));
        // Bounded updates channel with capacity 2 so the forwarder blocks on send().
        let (utx, mut urx) = mpsc::channel::<J>(2);
        let stop_tap = CancellationToken::new();
        let fwd = spawn_prompt_forwarder(cursor, utx, stop_tap.clone());
        let total = 12usize;
        for i in 0..total {
            push_text_event(&log, i).await;
        }
        let drain_task =
            tokio::spawn(async move { drain_prompt_forwarder(&stop_tap, fwd, PROMPT_DRAIN_TIMEOUT).await });
        let mut received = Vec::new();
        while let Some(u) = urx.recv().await {
            received.push(u["content"]["text"].as_str().unwrap().to_string());
        }
        assert_eq!(drain_task.await.unwrap(), Ok(()));
        assert_eq!(received.len(), total, "dropped updates on full queue: {received:?}");
        for (i, text) in received.iter().enumerate() {
            assert_eq!(text, &format!("chunk-{i}"));
        }
    }

    /// b7b M8-CG #2: an update queue that stays full past the drain deadline is an error, not a
    /// silent success over lost output. Virtual time: the deadline passes without waiting.
    #[tokio::test(start_paused = true)]
    async fn drain_reports_updates_still_blocked_at_the_deadline() {
        let log = mare_kernel::EventLog::new();
        let cursor = log.open_cursor(std::sync::Arc::new(|_| Some(true)));
        let (utx, _urx_never_read) = mpsc::channel::<J>(1);
        let stop_tap = CancellationToken::new();
        let fwd = spawn_prompt_forwarder(cursor, utx, stop_tap.clone());
        for i in 0..3 {
            push_text_event(&log, i).await;
        }
        let res = drain_prompt_forwarder(&stop_tap, fwd, Duration::from_millis(50)).await;
        let err = res.expect_err("a drain that timed out must not report success");
        assert!(err.contains("not delivered"), "{err}");
    }

    #[tokio::test]
    async fn prompt_forwarder_exits_promptly_on_disconnect() {
        let log = mare_kernel::EventLog::new();
        let cursor = log.open_cursor(std::sync::Arc::new(|_| Some(true)));
        let (utx, urx) = mpsc::channel::<J>(1);
        let stop_tap = CancellationToken::new();
        let fwd = spawn_prompt_forwarder(cursor, utx, stop_tap.clone());
        push_text_event(&log, 0).await;
        drop(urx);
        let res =
            tokio::time::timeout(Duration::from_secs(1), drain_prompt_forwarder(&stop_tap, fwd, PROMPT_DRAIN_TIMEOUT))
                .await
                .expect("forwarder did not exit on disconnect");
        assert_eq!(res, Ok(()));
    }

    /// b7b M8-CG #3: a cancel covers a prompt accepted before it even when that prompt has not
    /// started yet, and does not reach a prompt accepted after it.
    #[test]
    fn cancel_covers_prompts_accepted_before_it_and_not_after() {
        let cancels = TurnCancels::default();
        cancels.open("s");
        let queued = cancels.current("s").unwrap();
        assert!(cancels.cancel("s"));
        assert!(queued.is_cancelled(), "the prompt accepted before the cancel must see it");
        let later = cancels.current("s").unwrap();
        assert!(!later.is_cancelled(), "a prompt accepted after the cancel must run");
    }

    /// b7b M8-CG #4: cancels from the client never allocate per message: unknown sessions are
    /// ignored and a flood of cancels for a live session keeps one token.
    #[test]
    fn cancel_floods_and_unknown_sessions_stay_bounded() {
        let cancels = TurnCancels::default();
        for i in 0..10_000 {
            assert!(!cancels.cancel(&format!("unknown-{i}")));
        }
        cancels.open("s");
        for _ in 0..10_000 {
            assert!(cancels.cancel("s"));
        }
        assert_eq!(cancels.map().len(), 1, "only live sessions hold state");
        cancels.close("s");
        assert!(cancels.map().is_empty());
        assert!(!cancels.cancel("s"), "a closed session ignores cancels");
    }

    /// b7b M8-CG #8: an unconfirmed close answers the client with the error but keeps the session
    /// closing until a later attempt confirms; only then is it released.
    #[tokio::test]
    async fn unconfirmed_close_is_released_once_a_later_attempt_confirms() {
        let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let released = std::rc::Rc::new(std::cell::Cell::new(false));
        let (a, r) = (attempts.clone(), released.clone());
        close_until_confirmed(
            move || {
                let n = a.get() + 1;
                a.set(n);
                async move { if n < 3 { Err("stop_unconfirmed".to_string()) } else { Ok(()) } }
            },
            move |res| {
                let _ = reply_tx.send(res);
            },
            move || r.set(true),
        )
        .await;
        assert_eq!(reply_rx.await.unwrap(), Err("stop_unconfirmed".to_string()), "the client hears the first result");
        assert_eq!(attempts.get(), 3, "retried until confirmed");
        assert!(released.get(), "released after the confirming attempt");
    }

    #[tokio::test]
    async fn confirmed_close_is_released_after_one_attempt() {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let released = std::rc::Rc::new(std::cell::Cell::new(false));
        let r = released.clone();
        close_until_confirmed(
            || async { Ok(()) },
            move |res| {
                let _ = reply_tx.send(res);
            },
            move || r.set(true),
        )
        .await;
        assert_eq!(reply_rx.await.unwrap(), Ok(()));
        assert!(released.get());
    }
}
