//! Which tokens the server has not cached may be checked with GitHub now (SPEC §10.2). Each check costs GitHub
//! calls, and checks of made-up tokens are bad-credential requests, which GitHub answers by blocking the server for
//! everyone; so new tokens pass a token bucket. A token GitHub accepted before passes without one: its user is
//! served whatever new tokens are waiting.

use std::time::Duration;

use crate::token_bucket::{TokenBucket, TokenBucketConfig};

/// How long a token GitHub accepted is remembered as known: a reader App user token's life.
const KNOWN_TTL: Duration = Duration::from_secs(8 * 60 * 60);

pub struct NewTokens {
    /// Hashes of the tokens GitHub accepted within [`KNOWN_TTL`].
    known: moka::future::Cache<[u8; 32], ()>,
    server: TokenBucket,
}

impl NewTokens {
    pub fn new(server: TokenBucketConfig) -> Self {
        Self {
            known: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(KNOWN_TTL)
                .build(),
            server: TokenBucket::new(server),
        }
    }

    /// Records GitHub's answer to a check of the token with this hash: accepted, it is known; refused (revoked or
    /// expired), it is new again.
    pub async fn checked(&self, hash: [u8; 32], accepted: bool) {
        match accepted {
            true => self.known.insert(hash, ()).await,
            false => self.known.invalidate(&hash).await,
        }
    }

    /// Whether the token with this hash may be checked with GitHub now, or the whole seconds until it may.
    pub fn admit(&self, hash: &[u8; 32]) -> Result<(), u64> {
        admit(self.known.contains_key(hash), || self.server.take())
    }
}

/// The rule: a known token passes and takes nothing; a new one takes from the `server`'s bucket.
fn admit(known: bool, server: impl FnOnce() -> Result<(), u64>) -> Result<(), u64> {
    match known {
        true => Ok(()),
        false => server(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_token_passes_without_asking_the_server_bucket() {
        assert_eq!(admit(true, || panic!("asked the server bucket")), Ok(()));
        assert_eq!(admit(false, || Err(7)), Err(7));
        assert_eq!(admit(false, || Ok(())), Ok(()));
    }

    /// A bucket of one, refilling too slowly to come back while the test runs.
    const ONE: TokenBucketConfig = TokenBucketConfig {
        burst: 1,
        per_second: 0.001,
    };

    #[tokio::test]
    async fn a_known_tokens_rechecks_take_nothing_from_the_server_bucket() {
        let tokens = NewTokens::new(ONE);
        let (known, new, newer) = ([1; 32], [2; 32], [3; 32]);
        tokens.checked(known, true).await;
        for _ in 0..10 {
            assert_eq!(tokens.admit(&known), Ok(()));
        }
        // The bucket's one token is still there.
        assert_eq!(tokens.admit(&new), Ok(()));
        assert!(tokens.admit(&newer).is_err());
        // Refused by GitHub since, it is new again and waits like any other.
        tokens.checked(known, false).await;
        assert!(tokens.admit(&known).is_err());
    }
}
