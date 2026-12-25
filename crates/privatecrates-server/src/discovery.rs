//! Whether tenants are known yet, and how tenant discovery retries until they are.
//!
//! The server starts without asking GitHub anything. Until a discovery succeeds `Tenants` refuses every lookup, and
//! `/healthz`, derived from `Tenants`, says why. Registry hosts and the account API wait for the first discovery, up
//! to `Config::first_discovery_wait`, and answer 503 if it has not succeeded by then; after a success, a failed
//! discovery keeps the last known tenants serving.

use std::{future::Future, sync::Arc, time::Duration};

use axum::{
    Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
};

use crate::{
    AppState,
    github::{AppKind, GitHub, GitHubError},
    tenant::{DiscoveryError, NotDiscovered},
};

/// `router`, its routes each holding a request until the first discovery ends, at most
/// `Config::first_discovery_wait`, so a request that reaches a server still starting is answered rather than refused.
/// Past the wait the route's lookups refuse as before. For the routers that look tenants up; never `/healthz`, which
/// deploys wait on.
pub fn waits_for_tenants(
    router: Router<Arc<AppState>>,
    state: &Arc<AppState>,
) -> Router<Arc<AppState>> {
    router.route_layer(middleware::from_fn_with_state(
        state.clone(),
        wait_for_first_discovery,
    ))
}

async fn wait_for_first_discovery(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    state
        .tenants
        .first_discovery(state.config.first_discovery_wait)
        .await;
    next.run(request).await
}

/// What `/healthz` answers for `Tenants::status`. Deploys wait for its 200, so a server that has never known its
/// tenants never replaces one that does.
pub fn health(status: Result<(), NotDiscovered>) -> (StatusCode, &'static str) {
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    match status {
        Ok(()) => (StatusCode::OK, "ok"),
        Err(NotDiscovered::Discovering) => (unavailable, "discovering tenants"),
        Err(NotDiscovered::Refused(AppKind::Reader)) => {
            (unavailable, "GitHub refused the Reader App")
        }
        Err(NotDiscovered::Refused(AppKind::Storage)) => {
            (unavailable, "GitHub refused the Storage App")
        }
        Err(NotDiscovered::Failed) => (unavailable, "tenant discovery failed; see the log"),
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

/// How long to wait after a discovery failed with `error`, the `failures`th failure in a row: the [`retry_delay`],
/// or longer when GitHub asked us to wait longer, since asking again sooner is refused and counts against the limit.
fn wait_after_failure(error: &DiscoveryError, failures: u32, every: Duration) -> Duration {
    let delay = retry_delay(failures, every);
    match error {
        DiscoveryError::GitHub {
            source: GitHubError::RateLimited { retry_after },
        } => delay.max(Duration::from_secs(*retry_after)),
        _ => delay,
    }
}

/// Runs discovery forever: at once, then `every` after a success, or after a failure [`wait_after_failure`], which
/// grows with each failure in a row, also after an earlier success. `on_failure` is told each failure and the wait
/// that follows it, for the log.
pub async fn keep_discovering<F, Fut>(
    mut attempt: F,
    mut on_failure: impl FnMut(&DiscoveryError, Duration),
    every: Duration,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), DiscoveryError>>,
{
    let mut failures: u32 = 0;
    loop {
        let wait = match attempt().await {
            Ok(()) => {
                failures = 0;
                every
            }
            Err(error) => {
                failures = failures.saturating_add(1);
                let wait = wait_after_failure(&error, failures, every);
                on_failure(&error, wait);
                wait
            }
        };
        tokio::time::sleep(wait).await;
    }
}

/// Logs a failed discovery. A refused App is named with its configured ID and the variables to check, never their
/// values.
pub fn log_failure(gh: &GitHub, error: &DiscoveryError, retry_in: Duration) {
    let retry_in_secs = retry_in.as_secs();
    match error {
        DiscoveryError::GitHub {
            source: GitHubError::AppRefused { app },
        } => {
            let prefix = app.env_prefix();
            log::error!(
                app:% = app,
                app_id = gh.app_id(*app),
                check:% = format!("{prefix}_ID and {prefix}_KMS_KEY or {prefix}_PRIVATE_KEY"),
                retry_in_secs;
                "GitHub refused the {app} App's credentials: check its id and its private key in this environment"
            );
        }
        other => {
            log::warn!(error:% = crate::log_chain::LogChain(other), retry_in_secs; "tenant discovery failed; retrying")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::time::Instant;

    use super::*;

    #[test]
    fn health_answers_each_state() {
        let unavailable = StatusCode::SERVICE_UNAVAILABLE;
        for (status, answer) in [
            (Ok(()), (StatusCode::OK, "ok")),
            (
                Err(NotDiscovered::Discovering),
                (unavailable, "discovering tenants"),
            ),
            (
                Err(NotDiscovered::Refused(AppKind::Reader)),
                (unavailable, "GitHub refused the Reader App"),
            ),
            (
                Err(NotDiscovered::Refused(AppKind::Storage)),
                (unavailable, "GitHub refused the Storage App"),
            ),
            (
                Err(NotDiscovered::Failed),
                (unavailable, "tenant discovery failed; see the log"),
            ),
        ] {
            assert_eq!(health(status), answer, "{status:?}");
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

    #[test]
    fn a_rate_limit_waits_at_least_as_long_as_github_asked() {
        let secs = Duration::from_secs;
        let every = secs(600);
        let limited = |retry_after| DiscoveryError::from(GitHubError::RateLimited { retry_after });
        for (error, failures, wait) in [
            (GitHubError::NotFound.into(), 1, secs(5)),
            (limited(3), 1, secs(5)),
            (limited(60), 1, secs(60)),
            (limited(60), 5, secs(80)),
            // GitHub's wait is kept past the cap: asking sooner is refused.
            (limited(3600), 1, secs(3600)),
            (limited(3600), 9, secs(3600)),
        ] {
            assert_eq!(
                wait_after_failure(&error, failures, every),
                wait,
                "{error}, {failures} failures"
            );
        }
    }

    /// Runs `keep_discovering` over `outcomes`, one per attempt, and answers when each attempt started and the waits
    /// it reported after each failure.
    async fn schedule(outcomes: Vec<Option<DiscoveryError>>) -> (Vec<u64>, Vec<u64>) {
        let start = Instant::now();
        let every = Duration::from_secs(600);
        let count = outcomes.len();
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let waits = Arc::new(Mutex::new(Vec::new()));
        let mut outcomes = outcomes.into_iter();
        let (seen, mut wake) = tokio::sync::mpsc::unbounded_channel();
        let (recorded, reported) = (attempts.clone(), waits.clone());
        let task = tokio::spawn(keep_discovering(
            move || {
                recorded
                    .lock()
                    .unwrap()
                    .push((Instant::now() - start).as_secs());
                let outcome = outcomes.next().flatten();
                seen.send(()).unwrap();
                async move { outcome.map_or(Ok(()), Err) }
            },
            move |_, wait| reported.lock().unwrap().push(wait.as_secs()),
            every,
        ));
        for _ in 0..count {
            wake.recv().await.unwrap();
        }
        task.abort();
        let attempts = attempts.lock().unwrap().clone();
        let waits = waits.lock().unwrap().clone();
        (attempts, waits)
    }

    #[tokio::test(start_paused = true)]
    async fn keep_discovering_backs_off_then_settles() {
        let failed = || Some(GitHubError::NotFound.into());
        let (attempts, waits) = schedule(vec![failed(), failed(), failed(), None, None]).await;
        assert_eq!(attempts, [0, 5, 15, 35, 35 + 600]);
        assert_eq!(waits, [5, 10, 20]);
    }

    #[tokio::test(start_paused = true)]
    async fn keep_discovering_backs_off_again_after_a_success_and_honours_a_rate_limit() {
        let failed = || Some(GitHubError::NotFound.into());
        let limited = || Some(GitHubError::RateLimited { retry_after: 3600 }.into());
        let (attempts, waits) =
            schedule(vec![None, limited(), failed(), None, failed(), None]).await;
        assert_eq!(
            attempts,
            [0, 600, 600 + 3600, 4200 + 10, 4210 + 600, 4810 + 5]
        );
        assert_eq!(waits, [3600, 10, 5]);
    }
}
