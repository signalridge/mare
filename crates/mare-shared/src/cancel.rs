//! Cancellation, expiration, and `!Send`-compatible `or_cancel` helpers (M8-D).
//!
//! Design after Codex `async-utils` (`OrCancelExt`) and `core/src/exec.rs` (`ExecExpiration`),
//! without `Send` bounds so `!Send` Lua `spawn_local` futures are supported.

use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Reason an operation stopped before completing naturally.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stop {
    Cancelled,
    TimedOut,
}

impl Stop {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }
}

/// Combined cancellation token and optional deadline.
///
/// When both a deadline and cancellation expire simultaneously, [`Stop::Cancelled`] wins.
#[derive(Clone, Debug, Default)]
pub struct Expiration {
    pub deadline: Option<Instant>,
    pub cancel: Option<CancellationToken>,
}

impl Expiration {
    pub fn never() -> Self {
        Self::default()
    }

    pub fn from_cancel(cancel: CancellationToken) -> Self {
        Self { deadline: None, cancel: Some(cancel) }
    }

    pub fn from_deadline(deadline: Instant) -> Self {
        Self { deadline: Some(deadline), cancel: None }
    }

    pub fn from_timeout(timeout: Duration) -> Self {
        Self::from_deadline(Instant::now() + timeout)
    }

    pub fn both(deadline: Option<Instant>, cancel: Option<CancellationToken>) -> Self {
        Self { deadline, cancel }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(CancellationToken::is_cancelled)
    }

    pub fn remaining(&self) -> Option<Duration> {
        self.deadline.map(|d| d.saturating_duration_since(Instant::now()))
    }

    /// Waits until either cancellation or deadline expires.
    /// If neither is set, pends forever.
    pub async fn wait(&self) -> Stop {
        if self.is_cancelled() {
            return Stop::Cancelled;
        }
        match (&self.cancel, self.deadline) {
            (Some(cancel), Some(deadline)) => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Stop::Cancelled,
                    _ = tokio::time::sleep_until(deadline) => Stop::TimedOut,
                }
            }
            (Some(cancel), None) => {
                cancel.cancelled().await;
                Stop::Cancelled
            }
            (None, Some(deadline)) => {
                tokio::time::sleep_until(deadline).await;
                Stop::TimedOut
            }
            (None, None) => std::future::pending().await,
        }
    }

    /// Runs `fut` until completion or expiration, preferring [`Stop::Cancelled`] if both are ready.
    pub async fn run<F: Future>(&self, fut: F) -> Result<F::Output, Stop> {
        if self.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        tokio::select! {
            biased;
            stop = self.wait() => Err(stop),
            res = fut => Ok(res),
        }
    }
}

/// `!Send`-compatible cancellation extension for futures (including Lua `spawn_local` futures).
pub trait OrCancelExt: Sized {
    type Output;

    #[allow(async_fn_in_trait)]
    async fn or_cancel(self, token: &CancellationToken) -> Result<Self::Output, Stop>;

    #[allow(async_fn_in_trait)]
    async fn or_expire(self, expiration: &Expiration) -> Result<Self::Output, Stop>;
}

impl<F: Future> OrCancelExt for F {
    type Output = F::Output;

    async fn or_cancel(self, token: &CancellationToken) -> Result<Self::Output, Stop> {
        if token.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        tokio::select! {
            biased;
            _ = token.cancelled() => Err(Stop::Cancelled),
            res = self => Ok(res),
        }
    }

    async fn or_expire(self, expiration: &Expiration) -> Result<Self::Output, Stop> {
        expiration.run(self).await
    }
}

/// Races `fut` against up to two cancellation tokens (e.g. connection/request and session).
pub async fn or_cancel_both<F: Future>(
    fut: F,
    primary: &CancellationToken,
    secondary: Option<&CancellationToken>,
) -> Result<F::Output, Stop> {
    if primary.is_cancelled() || secondary.is_some_and(CancellationToken::is_cancelled) {
        return Err(Stop::Cancelled);
    }
    match secondary {
        Some(sec) => tokio::select! {
            biased;
            _ = primary.cancelled() => Err(Stop::Cancelled),
            _ = sec.cancelled() => Err(Stop::Cancelled),
            res = fut => Ok(res),
        },
        None => fut.or_cancel(primary).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[tokio::test]
    async fn or_cancel_supports_non_send_futures() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let token = CancellationToken::new();
                let rc = Rc::new(42);
                let res = async move {
                    tokio::task::yield_now().await;
                    *rc
                }
                .or_cancel(&token)
                .await;
                assert_eq!(res, Ok(42));
            })
            .await;
    }

    #[tokio::test]
    async fn simultaneous_cancel_and_timeout_returns_cancelled() {
        let token = CancellationToken::new();
        token.cancel();
        let exp = Expiration::both(Some(Instant::now()), Some(token));
        let res = std::future::pending::<()>().or_expire(&exp).await;
        assert_eq!(res, Err(Stop::Cancelled));
    }

    #[tokio::test]
    async fn expiration_times_out_when_not_cancelled() {
        let token = CancellationToken::new();
        let exp = Expiration::both(Some(Instant::now() + Duration::from_millis(10)), Some(token));
        let res = std::future::pending::<()>().or_expire(&exp).await;
        assert_eq!(res, Err(Stop::TimedOut));
    }
}
