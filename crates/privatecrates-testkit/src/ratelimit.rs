//! GitHub's REST API rate limits as the fake applies them: an hourly primary budget and secondary limits on
//! requests in flight and points a minute, per principal, on the fake's own clock.
//!
//! Every limit is GitHub's published one, from "Rate limits for the REST API":
//! <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use axum::http::Method;

/// A user access token's requests an hour.
/// <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>
pub(crate) const USER_TOKEN_LIMIT: u64 = 5_000;
/// An App installation's requests an hour, before it grows with the organisation.
/// <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>
const INSTALLATION_LIMIT: u64 = 5_000;
/// Repositories and users an installation's organisation has before each adds to its limit.
/// <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>
const INSTALLATION_FREE_SEATS: u64 = 20;
/// Requests an hour each repository over [`INSTALLATION_FREE_SEATS`] adds to an installation's limit.
/// <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>
const INSTALLATION_PER_REPOSITORY: u64 = 50;
/// Requests an hour each user over [`INSTALLATION_FREE_SEATS`] adds to an installation's limit.
/// <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>
const INSTALLATION_PER_USER: u64 = 50;
/// The most an installation's hourly limit grows to.
/// <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>
const INSTALLATION_LIMIT_CAP: u64 = 12_500;
/// Requests a principal may have in flight at once.
/// <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>
const MAX_IN_FLIGHT: u64 = 100;
/// Points a principal may spend a minute.
/// <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>
const POINTS_PER_MINUTE: u64 = 900;
/// Points a GET, HEAD or OPTIONS request costs.
/// <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>
const READ_POINTS: u64 = 1;
/// Points a POST, PATCH, PUT or DELETE request costs.
/// <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>
const WRITE_POINTS: u64 = 5;
/// How long to wait after a secondary limit when GitHub gives no other figure: at least a minute.
/// <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>
const SECONDARY_WAIT: Duration = Duration::from_secs(60);

const HOUR: Duration = Duration::from_secs(3_600);
const MINUTE: Duration = Duration::from_secs(60);

/// Who a request's limits are counted against.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Principal {
    /// An App installation, by ID: every token minted for it shares its limits.
    Installation(u64),
    /// A user access token, by the token itself.
    UserToken(String),
}

/// The answer to a request, as GitHub's limits decide it. Times are on the fake's clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Admit {
    /// Run it: this request was counted, leaving `remaining` of `limit` until `reset_at`.
    Allowed {
        limit: u64,
        remaining: u64,
        used: u64,
        reset_at: Duration,
    },
    /// The hour's budget is spent until `reset_at`.
    Primary { limit: u64, reset_at: Duration },
    /// Too many requests in flight, or too many points this minute: try again after `retry_after`.
    Secondary { retry_after: Duration },
}

/// An installation's hourly limit, for the repositories it can reach and the users of its organisation.
pub(crate) fn installation_limit(repositories: u64, users: u64) -> u64 {
    let grown = INSTALLATION_LIMIT
        + repositories.saturating_sub(INSTALLATION_FREE_SEATS) * INSTALLATION_PER_REPOSITORY
        + users.saturating_sub(INSTALLATION_FREE_SEATS) * INSTALLATION_PER_USER;
    grown.min(INSTALLATION_LIMIT_CAP)
}

fn points(method: &Method) -> u64 {
    if [Method::GET, Method::HEAD, Method::OPTIONS].contains(method) {
        READ_POINTS
    } else {
        WRITE_POINTS
    }
}

/// A fixed window: it opens at the first request after the last one closed, as GitHub's hourly reset does.
struct Window {
    start: Duration,
    spent: u64,
}

impl Window {
    fn roll(&mut self, now: Duration, length: Duration) {
        if now >= self.start + length {
            self.start = now;
            self.spent = 0;
        }
    }
}

struct Usage {
    hour: Window,
    minute: Window,
    in_flight: u64,
    /// Every request seen, refused ones included.
    calls: u64,
}

/// A budget set for every principal: `limit` an hour, with `spent` already used of the hour ending at `until`.
struct Budget {
    limit: u64,
    spent: u64,
    until: Duration,
}

/// Each principal's use of its limits: one entry per principal seen.
#[derive(Default)]
pub(crate) struct RateLimits {
    usage: HashMap<Principal, Usage>,
    budget: Option<Budget>,
}

impl RateLimits {
    /// Counts a request from `principal`, whose hourly limit is `hourly`, and decides its answer. An allowed request
    /// is in flight until [`Self::end`].
    pub(crate) fn admit(
        &mut self,
        principal: Principal,
        hourly: u64,
        method: &Method,
        now: Duration,
    ) -> Admit {
        let limit = self.budget.as_ref().map_or(hourly, |b| b.limit);
        // A principal first seen while a set budget's hour runs joins that hour, with its reset.
        let (start, preset) = self
            .budget
            .as_ref()
            .filter(|b| now < b.until)
            .map_or((now, 0), |b| (b.until - HOUR, b.spent));
        let usage = self.usage.entry(principal).or_insert_with(|| Usage {
            hour: Window {
                start,
                spent: preset,
            },
            minute: Window {
                start: now,
                spent: 0,
            },
            in_flight: 0,
            calls: 0,
        });
        usage.calls += 1;
        usage.hour.roll(now, HOUR);
        usage.minute.roll(now, MINUTE);
        let reset_at = usage.hour.start + HOUR;
        if usage.hour.spent >= limit {
            return Admit::Primary { limit, reset_at };
        }
        if usage.in_flight >= MAX_IN_FLIGHT {
            return Admit::Secondary {
                retry_after: SECONDARY_WAIT,
            };
        }
        let points = points(method);
        if usage.minute.spent + points > POINTS_PER_MINUTE {
            return Admit::Secondary {
                retry_after: usage.minute.start + MINUTE - now,
            };
        }
        usage.minute.spent += points;
        usage.hour.spent += 1;
        usage.in_flight += 1;
        Admit::Allowed {
            limit,
            remaining: limit - usage.hour.spent,
            used: usage.hour.spent,
            reset_at,
        }
    }

    /// Ends an allowed request of `principal`'s.
    pub(crate) fn end(&mut self, principal: &Principal) {
        if let Some(usage) = self.usage.get_mut(principal) {
            usage.in_flight = usage.in_flight.saturating_sub(1);
        }
    }

    /// [`Self::admit`] on shared limits, with the allowed request's end in the guard it returns.
    pub(crate) fn admit_shared(
        limits: &Arc<Mutex<Self>>,
        principal: Principal,
        hourly: u64,
        method: &Method,
        now: Duration,
    ) -> (Admit, Option<InFlight>) {
        let admit = lock(limits).admit(principal.clone(), hourly, method, now);
        let in_flight = matches!(admit, Admit::Allowed { .. }).then(|| InFlight {
            limits: Arc::clone(limits),
            principal,
        });
        (admit, in_flight)
    }

    /// From `now` every principal has `limit` requests an hour, with `remaining` of them left in its current hour.
    pub(crate) fn set_budget(&mut self, remaining: u64, limit: u64, now: Duration) {
        let spent = limit.saturating_sub(remaining);
        for usage in self.usage.values_mut() {
            usage.hour = Window { start: now, spent };
        }
        self.budget = Some(Budget {
            limit,
            spent,
            until: now + HOUR,
        });
    }

    /// The requests seen from `principal`, refused ones included.
    pub(crate) fn calls_by(&self, principal: &Principal) -> u64 {
        self.usage.get(principal).map_or(0, |u| u.calls)
    }

    /// The requests seen from every user token, refused ones included.
    pub(crate) fn user_token_calls(&self) -> u64 {
        self.usage
            .iter()
            .filter(|(p, _)| matches!(p, Principal::UserToken(_)))
            .map(|(_, u)| u.calls)
            .sum()
    }
}

/// The counts stay whole whatever panicked while holding the lock, so a poisoned lock is still read.
pub(crate) fn lock(limits: &Mutex<RateLimits>) -> std::sync::MutexGuard<'_, RateLimits> {
    limits.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An allowed request in flight: dropping it ends the request.
pub(crate) struct InFlight {
    limits: Arc<Mutex<RateLimits>>,
    principal: Principal,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        lock(&self.limits).end(&self.principal);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    const INSTALLATION: Principal = Principal::Installation(7);

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    /// Admits a request and ends it at once, as a quick answer does.
    fn call(
        limits: &mut RateLimits,
        principal: &Principal,
        hourly: u64,
        method: &Method,
        now: Duration,
    ) -> Admit {
        let admit = limits.admit(principal.clone(), hourly, method, now);
        if matches!(admit, Admit::Allowed { .. }) {
            limits.end(principal);
        }
        admit
    }

    #[test]
    fn installation_limit_grows_with_repositories_and_users_to_its_cap() {
        for (repositories, users, limit) in [
            (0, 0, 5_000),
            (20, 20, 5_000),
            (21, 20, 5_050),
            (20, 30, 5_500),
            (60, 60, 9_000),
            // 5,000 + 80 × 50 + 80 × 50 = 13,000, past the cap.
            (100, 100, 12_500),
        ] {
            assert_eq!(
                installation_limit(repositories, users),
                limit,
                "{repositories} repositories, {users} users"
            );
        }
    }

    #[test]
    fn primary_limit_refuses_the_call_after_the_last_and_resets_after_the_hour() {
        let mut limits = RateLimits::default();
        let start = secs(100);
        for n in 1..=5 {
            assert_eq!(
                call(
                    &mut limits,
                    &INSTALLATION,
                    5,
                    &Method::GET,
                    start + secs(n * 60)
                ),
                Admit::Allowed {
                    limit: 5,
                    remaining: 5 - n,
                    used: n,
                    reset_at: start + secs(60) + HOUR,
                }
            );
        }
        let reset_at = start + secs(60) + HOUR;
        assert_eq!(
            call(
                &mut limits,
                &INSTALLATION,
                5,
                &Method::GET,
                reset_at - secs(1)
            ),
            Admit::Primary { limit: 5, reset_at }
        );
        assert_eq!(
            call(&mut limits, &INSTALLATION, 5, &Method::GET, reset_at),
            Admit::Allowed {
                limit: 5,
                remaining: 4,
                used: 1,
                reset_at: reset_at + HOUR,
            }
        );
        assert_eq!(limits.calls_by(&INSTALLATION), 7);
    }

    #[test]
    fn writes_cost_five_points_and_the_minute_budget_refuses_the_181st_post() {
        let mut limits = RateLimits::default();
        let now = secs(10);
        for _ in 0..180 {
            let admit = call(&mut limits, &INSTALLATION, 12_500, &Method::POST, now);
            assert!(matches!(admit, Admit::Allowed { .. }), "{admit:?}");
        }
        assert_eq!(
            call(
                &mut limits,
                &INSTALLATION,
                12_500,
                &Method::POST,
                now + secs(15)
            ),
            Admit::Secondary {
                retry_after: secs(45)
            }
        );
        assert_eq!(
            call(
                &mut limits,
                &INSTALLATION,
                12_500,
                &Method::GET,
                now + secs(15)
            ),
            Admit::Secondary {
                retry_after: secs(45)
            },
            "900 points are spent: even a read waits"
        );
        let admit = call(
            &mut limits,
            &INSTALLATION,
            12_500,
            &Method::POST,
            now + MINUTE,
        );
        assert!(
            matches!(admit, Admit::Allowed { used: 181, .. }),
            "{admit:?}"
        );
    }

    #[test]
    fn the_hundred_and_first_request_in_flight_is_refused() {
        let mut limits = RateLimits::default();
        let now = secs(10);
        for _ in 0..100 {
            let admit = limits.admit(INSTALLATION, 5_000, &Method::GET, now);
            assert!(matches!(admit, Admit::Allowed { .. }), "{admit:?}");
        }
        assert_eq!(
            limits.admit(INSTALLATION, 5_000, &Method::GET, now),
            Admit::Secondary {
                retry_after: SECONDARY_WAIT
            }
        );
        limits.end(&INSTALLATION);
        let admit = limits.admit(INSTALLATION, 5_000, &Method::GET, now);
        assert!(
            matches!(admit, Admit::Allowed { used: 101, .. }),
            "{admit:?}"
        );
    }

    #[test]
    fn an_in_flight_guard_ends_its_request_when_dropped() {
        let limits = Arc::new(Mutex::new(RateLimits::default()));
        let now = secs(10);
        let guards: Vec<InFlight> = (0..100)
            .map(|_| {
                RateLimits::admit_shared(&limits, INSTALLATION, 5_000, &Method::GET, now)
                    .1
                    .expect("allowed")
            })
            .collect();
        let (refused, none) =
            RateLimits::admit_shared(&limits, INSTALLATION, 5_000, &Method::GET, now);
        assert!(matches!(refused, Admit::Secondary { .. }), "{refused:?}");
        assert!(none.is_none(), "a refused request is not in flight");
        drop(guards);
        let (admit, _guard) =
            RateLimits::admit_shared(&limits, INSTALLATION, 5_000, &Method::GET, now);
        assert!(matches!(admit, Admit::Allowed { .. }), "{admit:?}");
    }

    #[test]
    fn one_principal_spending_its_budget_leaves_another_untouched() {
        let mut limits = RateLimits::default();
        let user = Principal::UserToken("ghu_ada".into());
        let now = secs(10);
        for _ in 0..3 {
            call(&mut limits, &INSTALLATION, 3, &Method::GET, now);
        }
        assert!(matches!(
            call(&mut limits, &INSTALLATION, 3, &Method::GET, now),
            Admit::Primary { .. }
        ));
        assert_eq!(
            call(&mut limits, &user, 3, &Method::GET, now),
            Admit::Allowed {
                limit: 3,
                remaining: 2,
                used: 1,
                reset_at: now + HOUR,
            }
        );
        assert_eq!(limits.calls_by(&INSTALLATION), 4);
        assert_eq!(limits.calls_by(&user), 1);
    }

    #[test]
    fn a_set_budget_applies_to_every_principal_for_the_hour() {
        let mut limits = RateLimits::default();
        let user = Principal::UserToken("ghu_ada".into());
        // The installation's own hour opened 59 minutes before the budget is set; the user is first seen after.
        call(&mut limits, &INSTALLATION, 5_000, &Method::GET, secs(10));
        let set_at = secs(10) + HOUR - MINUTE;
        limits.set_budget(400, 4_000, set_at);
        for principal in [&INSTALLATION, &user] {
            let admit = call(
                &mut limits,
                principal,
                5_000,
                &Method::GET,
                set_at + MINUTE * 2,
            );
            assert_eq!(
                admit,
                Admit::Allowed {
                    limit: 4_000,
                    remaining: 399,
                    used: 3_601,
                    reset_at: set_at + HOUR,
                },
                "{principal:?}"
            );
        }
        let admit = call(&mut limits, &user, 5_000, &Method::GET, set_at + HOUR);
        assert!(
            matches!(
                admit,
                Admit::Allowed {
                    limit: 4_000,
                    remaining: 3_999,
                    ..
                }
            ),
            "a new hour starts full: {admit:?}"
        );
    }

    /// xorshift64: a seeded sequence, so a failing run is repeated from its printed seed.
    fn next(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    #[test]
    fn allowed_calls_in_any_hour_window_never_exceed_the_limit() {
        const LIMIT: u64 = 40;
        for seed in 1..=64_u64 {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let principals = [
                Principal::Installation(1),
                Principal::Installation(2),
                Principal::UserToken("ghu_ada".into()),
            ];
            let mut limits = RateLimits::default();
            let mut now = Duration::ZERO;
            // (principal, the hour's reset) → (calls allowed in it, the first one's time).
            let mut hours: HashMap<(Principal, Duration), (u64, Duration)> = HashMap::new();
            for _ in 0..2_000 {
                let roll = next(&mut state);
                if roll.is_multiple_of(4) {
                    now += secs(next(&mut state) % 900);
                    continue;
                }
                let principal = &principals[(roll >> 8) as usize % principals.len()];
                let method = if roll.is_multiple_of(3) {
                    Method::POST
                } else {
                    Method::GET
                };
                if let Admit::Allowed { reset_at, .. } =
                    call(&mut limits, principal, LIMIT, &method, now)
                {
                    let (count, first) = hours
                        .entry((principal.clone(), reset_at))
                        .or_insert((0, now));
                    *count += 1;
                    assert!(
                        *count <= LIMIT,
                        "seed {seed}: {count} calls allowed in one hour"
                    );
                    assert!(
                        reset_at - *first <= HOUR && now < reset_at,
                        "seed {seed}: an hour's calls span past it"
                    );
                }
            }
        }
    }
}
