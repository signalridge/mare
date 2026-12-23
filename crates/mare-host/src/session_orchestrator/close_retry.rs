//! Automatic `begin_close` confirmation retries.

use std::future::Future;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::DEFAULT_CLOSE_MAX_RETRIES;

/// Completion metadata returned by [`close_with_retry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CloseRetryOutcome {
    pub confirmed: bool,
    pub cancelled: bool,
    pub retries: usize,
}

/// Close a session until its stop is confirmed (within default retry bounds), answering once after
/// the first attempt and firing `done` when finished.
pub async fn close_until_confirmed<F, Fut>(attempt: F, answer: impl FnOnce(Result<(), String>), done: impl FnOnce())
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let _ = close_with_retry(
        true,
        DEFAULT_CLOSE_MAX_RETRIES,
        Duration::ZERO,
        CancellationToken::new(),
        attempt,
        answer,
        done,
    )
    .await;
}

/// Close a session with optional bounded retries and cancellation support until `attempt`
/// confirms (`Ok(())`), invoking `answer` after the first attempt and `done` after completion.
pub async fn close_with_retry<F, Fut>(
    retry_until_confirmed: bool,
    max_retries: usize,
    backoff: Duration,
    cancel: CancellationToken,
    mut attempt: F,
    answer: impl FnOnce(Result<(), String>),
    done: impl FnOnce(),
) -> CloseRetryOutcome
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let first = attempt().await;
    let mut confirmed = first.is_ok();
    answer(first);
    let mut retries = 0usize;
    let mut cancelled = false;
    if retry_until_confirmed && !confirmed {
        while retries < max_retries {
            if cancel.is_cancelled() {
                cancelled = true;
                break;
            }
            if !backoff.is_zero() {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        cancelled = true;
                        break;
                    }
                    _ = tokio::time::sleep(backoff) => {}
                }
            } else {
                tokio::task::yield_now().await;
                if cancel.is_cancelled() {
                    cancelled = true;
                    break;
                }
            }
            retries += 1;
            let retry_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    cancelled = true;
                    break;
                }
                res = attempt() => res,
            };
            if retry_res.is_ok() {
                confirmed = true;
                break;
            }
        }
    }
    done();
    CloseRetryOutcome { confirmed, cancelled, retries }
}
