//! Whether tenants are known yet, and how tenant discovery retries until they are.
//!
//! The server starts without asking GitHub anything. Until a discovery succeeds it knows no tenants, so registry
//! hosts answer 503 and `/healthz` says why; after that, a failed discovery keeps the last known tenants serving.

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
    /// No discovery has succeeded, and the last one failed another way: GitHub slow, down or unreachable.
    Unreachable,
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
            Readiness::Unreachable => (unavailable, "GitHub did not answer"),
        }
    }
}

/// The readiness after a discovery with this outcome.
pub fn next(current: Readiness, outcome: Result<(), &GitHubError>) -> Readiness {
    match (current, outcome) {
        (Readiness::Ready, _) | (_, Ok(())) => Readiness::Ready,
        (_, Err(GitHubError::AppRefused { app })) => Readiness::Refused(*app),
        (_, Err(_)) => Readiness::Unreachable,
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

    use proptest::prelude::*;
    use tokio::time::Instant;

    use super::*;

    /// A discovery's outcome: success, or a refusal of one App, or another failure.
    #[derive(Debug, Clone, Copy)]
    enum Outcome {
        Ok,
        Refused(AppKind),
        Other,
    }

    fn outcome() -> impl Strategy<Value = Outcome> {
        prop_oneof![
            Just(Outcome::Ok),
            Just(Outcome::Refused(AppKind::Reader)),
            Just(Outcome::Refused(AppKind::Storage)),
            Just(Outcome::Other),
        ]
    }

    fn error(outcome: Outcome) -> Option<GitHubError> {
        match outcome {
            Outcome::Ok => None,
            Outcome::Refused(app) => Some(GitHubError::AppRefused { app }),
            Outcome::Other => Some(GitHubError::NotFound),
        }
    }

    proptest! {
        #[test]
        fn readiness_is_ready_after_any_success_and_stays_ready(
            outcomes in proptest::collection::vec(outcome(), 0..20)
        ) {
            let mut readiness = Readiness::Discovering;
            let mut succeeded = false;
            for &o in &outcomes {
                let e = error(o);
                readiness = next(readiness, e.as_ref().map_or(Ok(()), Err));
                succeeded |= e.is_none();
                let expected = match (succeeded, o) {
                    (true, _) => Readiness::Ready,
                    (false, Outcome::Refused(app)) => Readiness::Refused(app),
                    (false, _) => Readiness::Unreachable,
                };
                prop_assert_eq!(readiness, expected);
            }
            if outcomes.is_empty() {
                prop_assert_eq!(readiness, Readiness::Discovering);
            }
        }

        #[test]
        fn retry_delay_grows_and_is_capped(failures in any::<u32>(), cap_secs in any::<u64>()) {
            let cap = Duration::from_secs(cap_secs);
            let delay = retry_delay(failures, cap);
            prop_assert!(delay <= cap);
            prop_assert!(delay <= retry_delay(failures.saturating_add(1), cap));
            prop_assert_eq!(retry_delay(1, cap), FIRST_RETRY.min(cap));
            prop_assert!(retry_delay(u32::MAX, cap) <= cap);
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
