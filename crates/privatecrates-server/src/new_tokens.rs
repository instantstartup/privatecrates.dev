//! Which tokens the server has not cached may be checked with GitHub now (SPEC §10.2). Each check costs GitHub
//! calls, and checks of made-up tokens are bad-credential requests, which GitHub answers by blocking the server for
//! everyone; so new tokens pass token buckets: their organisation's share, then the server's. One organisation
//! spending its share leaves the others theirs. A token GitHub accepted before passes without either: its user is
//! served whatever new tokens are waiting.

use std::{sync::Arc, time::Duration};

use crate::token_bucket::{TokenBucket, TokenBucketConfig};

/// How long a token GitHub accepted is remembered as known: a reader App user token's life.
const KNOWN_TTL: Duration = Duration::from_secs(8 * 60 * 60);

/// How long an organisation's share is kept unused: long past the time it takes to refill, so one dropped was full.
const SHARE_IDLE: Duration = Duration::from_secs(10 * 60);

/// What GitHub answered a check of a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Accepted,
    /// The token is revoked, expired or made up.
    BadCredentials,
    /// The token is good, but not yet SSO-authorised for the organisation asked about.
    SsoRequired,
}

pub struct NewTokens {
    /// Hashes of the tokens GitHub accepted within [`KNOWN_TTL`].
    known: moka::future::Cache<[u8; 32], ()>,
    /// Organisation ID → its share of the checks, made full when first needed.
    organisations: moka::future::Cache<u64, Arc<TokenBucket>>,
    per_organisation: TokenBucketConfig,
    server: TokenBucket,
}

impl NewTokens {
    pub fn new(server: TokenBucketConfig, per_organisation: TokenBucketConfig) -> Self {
        // A share is made on a request: a config the bucket refuses is refused here, at start-up, instead.
        TokenBucket::new(per_organisation);
        Self {
            known: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(KNOWN_TTL)
                .build(),
            organisations: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_idle(SHARE_IDLE)
                .build(),
            per_organisation,
            server: TokenBucket::new(server),
        }
    }

    /// Records GitHub's answer to a check of the token with this hash: accepted, it is known; a bad credential, it is
    /// new again. An SSO refusal leaves it as it was: GitHub took the token, which is only not yet authorised for one
    /// organisation, and is still good wherever else it was accepted.
    pub async fn checked(&self, hash: [u8; 32], answer: Answer) {
        match answer {
            Answer::Accepted => self.known.insert(hash, ()).await,
            Answer::BadCredentials => self.known.invalidate(&hash).await,
            Answer::SsoRequired => {}
        }
    }

    /// Whether the token with this hash, sent to the organisation `org_id`'s registry, may be checked with GitHub
    /// now, or the whole seconds until it may.
    pub async fn admit(&self, hash: &[u8; 32], org_id: u64) -> Result<(), u64> {
        let share = match self.known.contains_key(hash) {
            true => None,
            false => Some(
                self.organisations
                    .get_with(org_id, async {
                        Arc::new(TokenBucket::new(self.per_organisation))
                    })
                    .await,
            ),
        };
        admit(share.as_deref().map(TokenBucket::take), || {
            self.server.take()
        })
    }
}

/// The rule over what the organisation's `share` answered, `None` for a known token: a known token passes and takes
/// nothing; a new one passes its share, then the `server`'s bucket. A share's refusal leaves the server's bucket
/// untouched, so one organisation's refused tokens cost the others nothing.
fn admit(
    share: Option<Result<(), u64>>,
    server: impl FnOnce() -> Result<(), u64>,
) -> Result<(), u64> {
    match share {
        None => Ok(()),
        Some(taken) => taken.and_then(|()| server()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_token_passes_its_share_then_the_server_and_a_known_one_neither() {
        let unasked = || panic!("asked the server bucket");
        assert_eq!(admit(None, unasked), Ok(()));
        assert_eq!(admit(Some(Err(4)), unasked), Err(4));
        assert_eq!(admit(Some(Ok(())), || Err(7)), Err(7));
        assert_eq!(admit(Some(Ok(())), || Ok(())), Ok(()));
    }

    /// A bucket of one, refilling too slowly to come back while the test runs.
    const ONE: TokenBucketConfig = TokenBucketConfig {
        burst: 1,
        per_second: 0.001,
    };

    const TWO: TokenBucketConfig = TokenBucketConfig { burst: 2, ..ONE };

    #[tokio::test]
    async fn a_known_tokens_rechecks_take_nothing_from_either_bucket() {
        let tokens = NewTokens::new(ONE, ONE);
        let (known, new, newer) = ([1; 32], [2; 32], [3; 32]);
        tokens.checked(known, Answer::Accepted).await;
        for _ in 0..10 {
            assert_eq!(tokens.admit(&known, 1).await, Ok(()));
        }
        // The organisation's one token and the server's are still there.
        assert_eq!(tokens.admit(&new, 1).await, Ok(()));
        assert!(tokens.admit(&newer, 2).await.is_err());
        // Refused by GitHub since, it is new again and waits like any other.
        tokens.checked(known, Answer::BadCredentials).await;
        assert!(tokens.admit(&known, 1).await.is_err());
    }

    #[tokio::test]
    async fn an_sso_refusal_leaves_a_known_token_known_and_a_new_one_new() {
        let tokens = NewTokens::new(ONE, ONE);
        let (known, new) = ([1; 32], [2; 32]);
        tokens.checked(known, Answer::Accepted).await;
        tokens.checked(known, Answer::SsoRequired).await;
        tokens.checked(new, Answer::SsoRequired).await;
        for _ in 0..10 {
            assert_eq!(tokens.admit(&known, 1).await, Ok(()));
        }
        // The new token takes the one token there is: SSO did not make it known.
        assert_eq!(tokens.admit(&new, 1).await, Ok(()));
        assert!(tokens.admit(&new, 1).await.is_err());
    }

    #[tokio::test]
    async fn an_organisation_past_its_share_leaves_the_server_bucket_to_the_others() {
        let tokens = NewTokens::new(TWO, ONE);
        assert_eq!(tokens.admit(&[1; 32], 1).await, Ok(()));
        for hash in 2..10 {
            assert!(tokens.admit(&[hash; 32], 1).await.is_err());
        }
        // Organisation 1's refusals took nothing from the server: its second token is there for organisation 2.
        assert_eq!(tokens.admit(&[10; 32], 2).await, Ok(()));
        assert!(tokens.admit(&[11; 32], 3).await.is_err());
    }
}
