//! Whether tenants are known yet, and how tenant discovery retries until they are.
//!
//! The server starts without asking GitHub anything. Until a discovery succeeds `Tenants` refuses every lookup, and
//! `/healthz`, derived from `Tenants`, says why. Registry hosts and the account API wait for the first discovery, up
//! to `Config::first_discovery_wait`, and answer 503 if it has not succeeded by then; after a success, a failed
//! discovery keeps the last known tenants serving.
//!
//! Every discovery runs in [`keep_discovering`], one at a time: at the timer, and when a request asks for one through
//! [`Demand`]. However many requests ask, runs start at most once per `Config::discovery_interval`, and each loads
//! only the organisations asked for since the last run started, beside those whose installations changed.

use std::{future::Future, sync::Arc, time::Duration};

use axum::{
    Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
};

use tokio::{sync::watch, time::Instant};

use crate::{
    AppState,
    github::{AppKind, GitHub, GitHubError},
    tenant::{DiscoveryError, NotDiscovered, Scope},
};

/// How a request's wait for the discovery it asked for ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    /// The run that carried the request succeeded.
    Ended,
    /// The run had not ended within the wait. It still runs; until it ends, the tenants known are the last run's.
    Pending,
}

/// The discoveries asked for and not yet started, and how the last run ended: the one record between the requests
/// that ask for a discovery and [`keep_discovering`], which runs them. A request that stops waiting cancels nothing:
/// what it asked for stays until a run takes it.
pub struct Demand {
    pending: watch::Sender<Pending>,
    ended: watch::Sender<Ended>,
}

struct Pending {
    /// What the next run loads for the requests waiting on it; none when no request is.
    scope: Option<Scope>,
    /// The next run's number.
    run: u64,
}

/// The last run to end, and how. Runs count from 1, so run 0 is none.
struct Ended {
    run: u64,
    outcome: Result<(), DiscoveryError>,
}

impl Default for Demand {
    fn default() -> Self {
        Self {
            pending: watch::Sender::new(Pending {
                scope: None,
                run: 1,
            }),
            ended: watch::Sender::new(Ended {
                run: 0,
                outcome: Ok(()),
            }),
        }
    }
}

impl Demand {
    /// Asks for a discovery that loads `scope`, and answers the number of the run that will, for [`Self::ended`].
    pub fn request(&self, scope: Scope) -> u64 {
        let mut run = 0;
        self.pending.send_modify(|pending| {
            pending.scope = Some(match pending.scope.take() {
                Some(asked) => asked.merge(scope),
                None => scope,
            });
            run = pending.run;
        });
        run
    }

    /// Waits for run `run` to end, and answers how it ended; once a later run has ended too, how that one did.
    pub async fn ended(&self, run: u64) -> Result<(), DiscoveryError> {
        let mut ended = self.ended.subscribe();
        let last = ended
            .wait_for(|last| last.run >= run)
            .await
            .expect("`self` holds the sender");
        last.outcome.clone()
    }

    /// Takes what the run starting now loads, with its number: everything when the timer is due, else what requests
    /// asked for. None when neither asks for a run.
    fn take(&self, timer_due: bool) -> Option<(u64, Scope)> {
        let mut taken = None;
        // The runner, the one receiver, needs no wake for its own change.
        self.pending.send_if_modified(|pending| {
            let asked = pending.scope.take();
            if let Some(scope) = if timer_due { Some(Scope::All) } else { asked } {
                taken = Some((pending.run, scope));
                pending.run += 1;
            }
            false
        });
        taken
    }
}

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

/// How long GitHub asked us to wait after `error`: asking again sooner is refused and counts against the limit.
fn retry_after(error: &DiscoveryError) -> Option<Duration> {
    match error {
        DiscoveryError::GitHub {
            source: GitHubError::RateLimited { retry_after },
        } => Some(Duration::from_secs(*retry_after)),
        _ => None,
    }
}

/// How long to wait after a discovery failed with `error`, the `failures`th failure in a row: the [`retry_delay`],
/// or longer when GitHub asked us to wait longer.
fn wait_after_failure(error: &DiscoveryError, failures: u32, every: Duration) -> Duration {
    let delay = retry_delay(failures, every);
    retry_after(error).map_or(delay, |after| delay.max(after))
}

/// What decides when the next run starts.
#[derive(Debug, Clone, Copy)]
struct Schedule {
    last_start: Option<Instant>,
    /// Until when GitHub limited our rate.
    limited_until: Option<Instant>,
    /// When the timer starts a run of every organisation: `every` after a success, [`wait_after_failure`] after a
    /// failure.
    timer_due: Instant,
    /// Failures in a row.
    failures: u32,
}

impl Schedule {
    fn new(timer_due: Instant) -> Self {
        Self {
            last_start: None,
            limited_until: None,
            timer_due,
            failures: 0,
        }
    }

    /// When the next run starts, `now` at the soonest: at `timer_due`, or as soon as allowed when a request asked for
    /// one; never within `interval` of the last start, nor before GitHub's rate limit lifts. A request does not wait
    /// out the backoff after other failures: `interval` already bounds how often requests call GitHub.
    fn next_start(&self, now: Instant, requested: bool, interval: Duration) -> Instant {
        let wanted = if requested { now } else { self.timer_due };
        let spaced = self.last_start.map(|start| start + interval);
        [spaced, self.limited_until]
            .into_iter()
            .flatten()
            .fold(wanted.max(now), Instant::max)
    }

    /// Only a run of every organisation moves the timer on: a run of a few leaves the others as the last full run
    /// read them, so requests, however frequent, never put the full run off.
    fn succeeded(&mut self, started: Instant, ended: Instant, full: bool, every: Duration) {
        *self = Self {
            last_start: Some(started),
            limited_until: None,
            timer_due: if full { ended + every } else { self.timer_due },
            failures: 0,
        };
    }

    /// Answers the wait before the timer tries again.
    fn failed(
        &mut self,
        started: Instant,
        ended: Instant,
        error: &DiscoveryError,
        every: Duration,
    ) -> Duration {
        let failures = self.failures.saturating_add(1);
        let wait = wait_after_failure(error, failures, every);
        *self = Self {
            last_start: Some(started),
            limited_until: retry_after(error).map(|after| ended + after),
            timer_due: ended + wait,
            failures,
        };
        wait
    }
}

/// Runs every discovery, one at a time, for as long as the server runs: when `demand` holds a request, and `every`
/// after a success of every organisation, or after a failure [`wait_after_failure`], which grows with each failure in a
/// row, also after an earlier success. When each starts is [`Schedule::next_start`]'s. Nothing runs until a request or
/// the timer asks. `attempt` runs one discovery of the scope given; `on_failure` is told each failure and the wait that
/// follows it, for the log.
pub async fn keep_discovering<F, Fut>(
    demand: &Demand,
    mut attempt: F,
    mut on_failure: impl FnMut(&DiscoveryError, Duration),
    every: Duration,
    interval: Duration,
) where
    F: FnMut(Scope) -> Fut,
    Fut: Future<Output = Result<(), DiscoveryError>>,
{
    let mut asked = demand.pending.subscribe();
    let mut schedule = Schedule::new(Instant::now() + every);
    loop {
        let requested = asked.borrow_and_update().scope.is_some();
        let at = schedule.next_start(Instant::now(), requested, interval);
        tokio::select! {
            () = tokio::time::sleep_until(at) => {}
            // `demand` holds the sender, and outlives this loop.
            _ = asked.changed() => continue,
        }
        let started = Instant::now();
        let Some((run, scope)) = demand.take(started >= schedule.timer_due) else {
            continue;
        };
        let full = scope == Scope::All;
        let outcome = attempt(scope).await;
        let ended = Instant::now();
        match &outcome {
            Ok(()) => schedule.succeeded(started, ended, full, every),
            Err(error) => {
                let wait = schedule.failed(started, ended, error, every);
                on_failure(error, wait);
            }
        }
        demand.ended.send_replace(Ended { run, outcome });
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

    const EVERY: Duration = Duration::from_secs(600);

    /// A `keep_discovering` running on its own task.
    struct Runner {
        demand: Arc<Demand>,
        /// Each run's start and what it loaded, in order.
        runs: Arc<Mutex<Vec<(Instant, Scope)>>>,
        /// The waits reported after each failure, in seconds.
        waits: Arc<Mutex<Vec<u64>>>,
        /// Told as each run starts.
        started: tokio::sync::mpsc::UnboundedReceiver<()>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Runner {
        /// Run `i` ends with `outcomes[i]`, a success once they run out, after `lengths[i % len]`, at once when there
        /// are none.
        fn start(
            every: Duration,
            interval: Duration,
            outcomes: Vec<Option<DiscoveryError>>,
            lengths: Vec<Duration>,
        ) -> Self {
            let demand = Arc::new(Demand::default());
            let runs: Arc<Mutex<Vec<(Instant, Scope)>>> = Arc::default();
            let waits: Arc<Mutex<Vec<u64>>> = Arc::default();
            let (seen, started) = tokio::sync::mpsc::unbounded_channel();
            let (recorded, reported) = (Arc::clone(&runs), Arc::clone(&waits));
            let mut outcomes = outcomes.into_iter();
            let ran = Arc::clone(&demand);
            let task = tokio::spawn(async move {
                let attempt = move |scope| {
                    let mut runs = recorded.lock().unwrap();
                    let length = lengths.get(runs.len() % lengths.len().max(1)).copied();
                    runs.push((Instant::now(), scope));
                    let outcome = outcomes.next().flatten();
                    seen.send(()).unwrap();
                    async move {
                        tokio::time::sleep(length.unwrap_or_default()).await;
                        outcome.map_or(Ok(()), Err)
                    }
                };
                let report = move |_: &DiscoveryError, wait: Duration| {
                    reported.lock().unwrap().push(wait.as_secs())
                };
                keep_discovering(&ran, attempt, report, every, interval).await
            });
            Self {
                demand,
                runs,
                waits,
                started,
                task,
            }
        }

        /// When each run started, in seconds from `start`.
        fn starts(&self, start: Instant) -> Vec<u64> {
            let runs = self.runs.lock().unwrap();
            runs.iter().map(|(at, _)| (*at - start).as_secs()).collect()
        }
    }

    /// Runs `keep_discovering` with no interval over `outcomes`, one per run, the first asked for, and answers when
    /// each run started and the waits it reported after each failure.
    async fn schedule(outcomes: Vec<Option<DiscoveryError>>) -> (Vec<u64>, Vec<u64>) {
        let start = Instant::now();
        let count = outcomes.len();
        let mut runner = Runner::start(EVERY, Duration::ZERO, outcomes, Vec::new());
        runner.demand.request(Scope::All);
        for _ in 0..count {
            runner.started.recv().await.unwrap();
        }
        runner.task.abort();
        let waits = runner.waits.lock().unwrap().clone();
        (runner.starts(start), waits)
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

    #[tokio::test(start_paused = true)]
    async fn next_start_spaces_runs_and_waits_for_github() {
        let now = Instant::now();
        let secs = Duration::from_secs;
        let interval = secs(10);
        let schedule = |last_start: u64, limited_until: Option<u64>, timer_due: u64| Schedule {
            last_start: Some(now - secs(last_start)),
            limited_until: limited_until.map(|s| now + secs(s)),
            timer_due: now + secs(timer_due),
            failures: 0,
        };
        for (name, schedule, requested, start) in [
            ("the timer alone", schedule(30, None, 570), false, secs(570)),
            (
                "a request within the interval",
                schedule(3, None, 597),
                true,
                secs(7),
            ),
            (
                "a request in a rate limit",
                schedule(3, Some(60), 60),
                true,
                secs(60),
            ),
            (
                "a request in a backoff",
                schedule(30, None, 320),
                true,
                secs(0),
            ),
        ] {
            assert_eq!(
                schedule.next_start(now, requested, interval) - now,
                start,
                "{name}"
            );
        }
    }

    /// xorshift64: a seeded sequence with no dependency.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// Runs start at least the interval apart, and each request is carried by the first run that starts at or after
    /// it, within the interval and one run's length of it; that run loads what its requests asked for, no more, unless
    /// it is the timer's run of every organisation, which starts at most `every`, the interval and one run's length
    /// after the last, however many requests come between.
    #[tokio::test(start_paused = true)]
    async fn requests_are_carried_by_the_next_run_and_runs_are_spaced() {
        let interval = crate::config::DISCOVERY_INTERVAL;
        for seed in 1..=100u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let lengths: Vec<Duration> = (0..50)
                .map(|_| Duration::from_millis(rng.below(5_001)))
                .collect();
            let longest = lengths.iter().copied().max().unwrap();
            // Inside the requests' window, so the timer comes due among them.
            let every = Duration::from_secs(20 + rng.below(41));
            let mut offsets: Vec<u64> = (0..=rng.below(50)).map(|_| rng.below(120_001)).collect();
            offsets.sort_unstable();
            let runner = Runner::start(every, interval, Vec::new(), lengths);
            let start = Instant::now();
            let mut requests = Vec::new();
            for offset in offsets {
                tokio::time::sleep_until(start + Duration::from_millis(offset)).await;
                let scope = Scope::org(1 + rng.below(5));
                let run = runner.demand.request(scope.clone());
                requests.push((Instant::now(), run, scope));
            }
            let last = requests.last().unwrap().1;
            runner.demand.ended(last).await.unwrap();
            tokio::time::sleep_until(start + Duration::from_secs(240)).await;
            let end = Instant::now();
            runner.task.abort();
            let runs = runner.runs.lock().unwrap().clone();
            let full = runs
                .iter()
                .filter(|(_, scope)| *scope == Scope::All)
                .map(|(at, _)| *at);
            let full: Vec<Instant> = std::iter::once(start)
                .chain(full)
                .chain(std::iter::once(end))
                .collect();
            for pair in full.windows(2) {
                let apart = pair[1] - pair[0];
                assert!(
                    apart <= every + interval + longest,
                    "seed {seed}: runs of every organisation {apart:?} apart, every {every:?}"
                );
            }
            for pair in runs.windows(2) {
                let apart = pair[1].0 - pair[0].0;
                assert!(apart >= interval, "seed {seed}: runs {apart:?} apart");
            }
            let mut asked: Vec<Option<Scope>> = vec![None; runs.len()];
            for (at, run, scope) in requests {
                let i = usize::try_from(run - 1).unwrap();
                let started = runs[i].0;
                assert!(
                    started >= at,
                    "seed {seed}: run {run} started before its request"
                );
                if let Some(before) = i.checked_sub(1).map(|j| runs[j].0) {
                    assert!(
                        before <= at,
                        "seed {seed}: run {run} was not the first after its request"
                    );
                }
                let late = started - at;
                assert!(
                    late <= interval + longest,
                    "seed {seed}: run {run} started {late:?} after its request"
                );
                asked[i] = Some(match asked[i].take() {
                    Some(other) => other.merge(scope),
                    None => scope,
                });
            }
            for (i, ((_, loaded), asked)) in runs.iter().zip(asked).enumerate() {
                if *loaded != Scope::All {
                    assert_eq!(Some(loaded), asked.as_ref(), "seed {seed}: run {}", i + 1);
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_waits_out_a_rate_limit() {
        let limited = GitHubError::RateLimited { retry_after: 60 }.into();
        let runner = Runner::start(
            EVERY,
            Duration::from_secs(10),
            vec![Some(limited)],
            Vec::new(),
        );
        let start = Instant::now();
        let first = runner.demand.request(Scope::All);
        assert!(matches!(
            runner.demand.ended(first).await,
            Err(DiscoveryError::GitHub {
                source: GitHubError::RateLimited { retry_after: 60 }
            })
        ));
        let second = runner.demand.request(Scope::org(1));
        runner.demand.ended(second).await.unwrap();
        assert_eq!(runner.starts(start), [0, 60]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_waiter_keeps_its_request() {
        let mut runner = Runner::start(EVERY, Duration::from_secs(10), Vec::new(), Vec::new());
        let start = Instant::now();
        let first = runner.demand.request(Scope::All);
        runner.demand.ended(first).await.unwrap();
        let demand = Arc::clone(&runner.demand);
        let waiter = tokio::spawn(async move {
            let run = demand.request(Scope::org(7));
            demand.ended(run).await
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        runner.started.recv().await.unwrap();
        runner.started.recv().await.unwrap();
        let runs = runner.runs.lock().unwrap().clone();
        let loaded: Vec<_> = runs
            .into_iter()
            .map(|(at, scope)| ((at - start).as_secs(), scope))
            .collect();
        assert_eq!(loaded, [(0, Scope::All), (10, Scope::org(7))]);
    }
}
