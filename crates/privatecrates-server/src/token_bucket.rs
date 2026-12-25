//! A token bucket: a burst, then a steady rate, read by a clock a test can pause.

use std::{
    sync::{Mutex, PoisonError},
    time::Duration,
};

use tokio::time::Instant;

/// How many may pass at once (`burst`), and how fast the bucket refills (`per_second`, more than zero).
#[derive(Clone, Copy, Debug)]
pub struct TokenBucketConfig {
    pub burst: u32,
    pub per_second: f64,
}

/// The bucket's state, as a theoretical arrival time: the bucket is full whenever `full_at` is not after now, and
/// each token taken moves it one emission interval later. Whole nanoseconds, so the rule is exact.
#[derive(Clone, Copy, Debug)]
struct Bucket {
    full_at: Instant,
}

impl TokenBucketConfig {
    /// Panics on a config that could never refill (`per_second` not more than zero, or so small its interval
    /// overflows) or never admit (`burst` of zero): those are mistakes in code, not in the environment.
    pub fn check(&self) {
        assert!(self.burst > 0, "a token bucket's burst must be at least 1");
        assert!(
            self.per_second > 0.0
                && interval_nanos(self) < u64::MAX as f64
                && interval(self).checked_mul(self.burst).is_some(),
            "a token bucket's per_second must be more than zero, and not so small its burst's interval overflows: {}",
            self.per_second
        );
    }
}

pub struct TokenBucket {
    config: TokenBucketConfig,
    bucket: Mutex<Bucket>,
}

impl TokenBucket {
    /// Starts full. Panics on a config [`TokenBucketConfig::check`] refuses.
    pub fn new(config: TokenBucketConfig) -> Self {
        config.check();
        Self {
            config,
            bucket: Mutex::new(Bucket {
                full_at: Instant::now(),
            }),
        }
    }

    /// Takes one token, or answers the whole seconds until one is there (at least 1).
    pub fn take(&self) -> Result<(), u64> {
        // The state is one instant, written whole, so a panic elsewhere while it was held cannot leave it torn.
        let mut bucket = self.bucket.lock().unwrap_or_else(PoisonError::into_inner);
        *bucket = take(*bucket, &self.config, Instant::now())?;
        Ok(())
    }
}

/// The time one token takes to come back, in nanoseconds, rounded up so the rate is never exceeded.
fn interval_nanos(config: &TokenBucketConfig) -> f64 {
    (1e9 / config.per_second).ceil()
}

fn interval(config: &TokenBucketConfig) -> Duration {
    Duration::from_nanos(interval_nanos(config) as u64)
}

/// The rule: the bucket after one token is taken at `now`, or the whole seconds to wait for one, at least 1.
fn take(state: Bucket, config: &TokenBucketConfig, now: Instant) -> Result<Bucket, u64> {
    let interval = interval(config);
    let after = state.full_at.max(now) + interval;
    let allowed = interval * config.burst;
    let ahead = after - now;
    if ahead <= allowed {
        return Ok(Bucket { full_at: after });
    }
    let wait = ahead - allowed;
    Err((wait.as_secs() + u64::from(wait.subsec_nanos() > 0)).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: TokenBucketConfig = TokenBucketConfig {
        burst: 3,
        per_second: 2.0,
    };

    fn full(now: Instant) -> Bucket {
        Bucket { full_at: now }
    }

    #[test]
    fn admits_the_burst_then_refuses_with_the_wait() {
        let now = Instant::now();
        let mut bucket = full(now);
        for _ in 0..CONFIG.burst {
            bucket = take(bucket, &CONFIG, now).unwrap();
        }
        // Half a second until a token at two a second: rounded up to whole seconds.
        assert_eq!(take(bucket, &CONFIG, now).unwrap_err(), 1);

        let slow = TokenBucketConfig {
            burst: 1,
            per_second: 0.1,
        };
        let bucket = take(full(now), &slow, now).unwrap();
        assert_eq!(take(bucket, &slow, now).unwrap_err(), 10);
        assert_eq!(
            take(bucket, &slow, now + Duration::from_millis(500)).unwrap_err(),
            10
        );
        assert_eq!(
            take(bucket, &slow, now + Duration::from_secs(9)).unwrap_err(),
            1
        );
    }

    #[test]
    fn refills_at_the_rate() {
        let now = Instant::now();
        let mut bucket = full(now);
        for _ in 0..CONFIG.burst {
            bucket = take(bucket, &CONFIG, now).unwrap();
        }
        // One token each half second, and no more.
        let later = now + Duration::from_millis(500);
        bucket = take(bucket, &CONFIG, later).unwrap();
        assert!(take(bucket, &CONFIG, later).is_err());
        // A long wait refills only up to the burst.
        let much_later = later + Duration::from_secs(60);
        for _ in 0..CONFIG.burst {
            bucket = take(bucket, &CONFIG, much_later).unwrap();
        }
        assert!(take(bucket, &CONFIG, much_later).is_err());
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

    #[test]
    fn never_admits_more_than_the_burst_and_the_rate_and_each_wait_is_enough() {
        const RATES: [f64; 5] = [0.001, 0.3, 2.0, 3.0, 20.0];
        for seed in 1..=200u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let config = TokenBucketConfig {
                burst: 1 + rng.below(10) as u32,
                per_second: RATES[rng.below(RATES.len() as u64) as usize],
            };
            let start = Instant::now();
            let (mut now, mut bucket, mut admitted) = (start, full(start), 0u64);
            for _ in 0..500 {
                now += Duration::from_millis(rng.below(3) * rng.below(2_000));
                match take(bucket, &config, now) {
                    Ok(next) => {
                        bucket = next;
                        admitted += 1;
                    }
                    Err(seconds) => {
                        assert!(seconds >= 1, "seed {seed}");
                        let after = now + Duration::from_secs(seconds);
                        assert!(take(bucket, &config, after).is_ok(), "seed {seed}");
                    }
                }
                let elapsed = (now - start).as_secs_f64();
                // A hair of slack for the floating-point product alone: the bucket's own arithmetic is exact.
                assert!(
                    admitted as f64 <= f64::from(config.burst) + config.per_second * elapsed + 1e-9,
                    "seed {seed}: {admitted} admitted in {elapsed}s with {config:?}"
                );
            }
        }
    }

    #[test]
    #[should_panic(expected = "per_second must be more than zero")]
    fn a_rate_of_zero_is_refused() {
        TokenBucket::new(TokenBucketConfig {
            burst: 1,
            per_second: 0.0,
        });
    }
}
