//! Whether tenants are known yet, and how tenant discovery retries until they are.
//!
//! The server starts without asking GitHub anything. Until a discovery succeeds `Tenants` refuses every lookup, so
//! registry hosts and the account API answer 503 and `/healthz` says why; after that, a failed discovery keeps the
//! last known tenants serving.

use std::{future::Future, time::Duration};

use axum::http::StatusCode;

use crate::github::{AppKind, GitHub, GitHubError};

/// Where tenant discovery stands. `AppState::discover` is its one writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// No discovery has finished yet.
    Discovering,
    /// No discovery has succeeded, and the last one failed because GitHub refused this App.
    Refused(AppKind),
    /// No discovery has succeeded, and the last one failed another way: GitHub did not answer in time, limited our
    /// rate, or answered with an error. The log says which.
    Failed,
    /// A discovery has succeeded. Its tenants serve, also while later discoveries fail.
    Ready,
}

impl Readiness {
    /// What `/healthz` answers. Deploys wait for its 200, so a server that has never known its tenants never
    /// replaces one that does.
    pub fn health(self) -> (StatusCode, &'static str) {
        let unavailable = StatusCode::SERVICE_UNAVAILABLE;
        match self {
            Readiness::Ready => (StatusCode::OK, "ok"),
            Readiness::Discovering => (unavailable, "discovering tenants"),
            Readiness::Refused(AppKind::Reader) => (unavailable, "GitHub refused the Reader App"),
            Readiness::Refused(AppKind::Storage) => (unavailable, "GitHub refused the Storage App"),
            Readiness::Failed => (unavailable, "tenant discovery failed; see the log"),
        }
    }
}

/// The readiness after a discovery with this outcome.
pub fn next(current: Readiness, outcome: Result<(), &GitHubError>) -> Readiness {
    match (current, outcome) {
        (Readiness::Ready, _) | (_, Ok(())) => Readiness::Ready,
        (_, Err(GitHubError::AppRefused { app })) => Readiness::Refused(*app),
        (_, Err(_)) => Readiness::Failed,
    }
}

/// The wait after the first failed discovery in a row.
const FIRST_RETRY: Duration = Duration::from_secs(5);

/// How long to wait after `failures` failed discoveries in a row: 5 s, doubling each time, never above `cap`.
pub fn retry_delay(failures: u32, cap: Duration) -> Duration {
    let factor = 2u32
        .checked_pow(failures.saturating_sub(1))
        .unwrap_or(u32::MAX);
    FIRST_RETRY.saturating_mul(factor).min(cap)
}

/// Runs discovery forever: at once, then `every` after a success, or after a failure a [`retry_delay`] that grows
/// with each failure in a row and is capped at `every`. `attempt` is given the wait that follows it if it fails, for
/// its log.
pub async fn keep_discovering<F, Fut>(mut attempt: F, every: Duration)
where
    F: FnMut(Duration) -> Fut,
    Fut: Future<Output = Result<(), GitHubError>>,
{
    let mut failures: u32 = 0;
    loop {
        let retry_in = retry_delay(failures.saturating_add(1), every);
        let wait = match attempt(retry_in).await {
            Ok(()) => {
                failures = 0;
                every
            }
            Err(_) => {
                failures = failures.saturating_add(1);
                retry_in
            }
        };
        tokio::time::sleep(wait).await;
    }
}

/// Logs a failed discovery. A refused App is named with its configured ID and the variables to check, never their
/// values.
pub fn log_failure(gh: &GitHub, error: &GitHubError, retry_in: Duration) {
    let retry_in_secs = retry_in.as_secs();
    match error {
        GitHubError::AppRefused { app } => {
            let prefix = app.env_prefix();
            log::error!(
                app:% = app,
                app_id = gh.app_id(*app),
                check:% = format!("{prefix}_ID and {prefix}_PRIVATE_KEY"),
                retry_in_secs;
                "GitHub refused the {app} App's credentials: check its id and its private key in this environment"
            );
        }
        other => log::warn!(error:% = other, retry_in_secs; "tenant discovery failed; retrying"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::time::Instant;

    use super::*;

    /// The four outcomes that matter to readiness: a success, a refusal of either App, and any other failure.
    fn outcome(i: usize) -> Option<GitHubError> {
        match i {
            0 => None,
            1 => Some(GitHubError::AppRefused {
                app: AppKind::Reader,
            }),
            2 => Some(GitHubError::AppRefused {
                app: AppKind::Storage,
            }),
            _ => Some(GitHubError::NotFound),
        }
    }

    /// Every sequence of up to four discoveries, each of the four outcomes.
    #[test]
    fn readiness_is_ready_after_any_success_and_stays_ready() {
        for len in 0..=4u32 {
            for sequence in 0..4usize.pow(len) {
                let mut readiness = Readiness::Discovering;
                let mut succeeded = false;
                let mut rest = sequence;
                for _ in 0..len {
                    let error = outcome(rest % 4);
                    rest /= 4;
                    readiness = next(readiness, error.as_ref().map_or(Ok(()), Err));
                    succeeded |= error.is_none();
                    let expected = match (succeeded, &error) {
                        (true, _) => Readiness::Ready,
                        (false, Some(GitHubError::AppRefused { app })) => Readiness::Refused(*app),
                        (false, _) => Readiness::Failed,
                    };
                    assert_eq!(readiness, expected, "sequence {sequence} of length {len}");
                }
                if len == 0 {
                    assert_eq!(readiness, Readiness::Discovering);
                }
            }
        }
    }

    #[test]
    fn retry_delay_grows_and_is_capped() {
        let secs = Duration::from_secs;
        let cap = secs(600);
        for (failures, cap, delay) in [
            (0, cap, secs(5)),
            (1, cap, secs(5)),
            (2, cap, secs(10)),
            (3, cap, secs(20)),
            (7, cap, secs(320)),
            (8, cap, secs(600)),
            (31, cap, secs(600)),
            (32, cap, secs(600)),
            (u32::MAX, cap, secs(600)),
            (1, secs(2), secs(2)),
            // Uncapped, the doubling stops at 2^31, and the factor saturates past it rather than wrapping.
            (32, Duration::MAX, secs(5 << 31)),
            (33, Duration::MAX, secs(5 * u64::from(u32::MAX))),
            (u32::MAX, Duration::MAX, secs(5 * u64::from(u32::MAX))),
        ] {
            assert_eq!(
                retry_delay(failures, cap),
                delay,
                "{failures} failures, cap {cap:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn keep_discovering_backs_off_then_settles() {
        let start = Instant::now();
        let every = Duration::from_secs(600);
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let (seen, mut wake) = tokio::sync::mpsc::unbounded_channel();
        let recorded = attempts.clone();
        let task = tokio::spawn(keep_discovering(
            move |_| {
                let mut at = recorded.lock().unwrap();
                at.push(Instant::now() - start);
                let fails = at.len() <= 3;
                seen.send(()).unwrap();
                async move {
                    match fails {
                        true => Err(GitHubError::NotFound),
                        false => Ok(()),
                    }
                }
            },
            every,
        ));
        for _ in 0..5 {
            wake.recv().await.unwrap();
        }
        task.abort();
        assert_eq!(
            *attempts.lock().unwrap(),
            [0, 5, 15, 35, 35 + 600].map(Duration::from_secs)
        );
    }
}
