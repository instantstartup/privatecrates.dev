//! Organisation member counts, which decide whether an organisation is free (docs/website-api.md).
//!
//! Counted with the reader App's installation token, which may read members, and cached for a day. The
//! `organization` webhooks drop a cached count as members join and leave, so the next read counts again; every
//! count is taken again from GitHub at least daily.

use std::time::{Duration, Instant};

use crate::github::{AppKind, GitHub, GitHubError};

/// How long a count is kept.
pub const COUNT_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Expires each count a day after it was taken from GitHub.
struct CountExpiry;

impl moka::Expiry<u64, u64> for CountExpiry {
    fn expire_after_create(&self, _org_id: &u64, _count: &u64, _at: Instant) -> Option<Duration> {
        Some(COUNT_TTL)
    }
}

pub struct Members {
    /// GitHub organisation ID → its number of members.
    counts: moka::future::Cache<u64, u64>,
}

impl Default for Members {
    fn default() -> Self {
        Self {
            counts: moka::future::Cache::builder()
                .max_capacity(100_000)
                .expire_after(CountExpiry)
                .build(),
        }
    }
}

impl Members {
    /// The organisation's member count, or `None` when it is unknown: the reader App is not installed there, or
    /// the lookup failed (logged). `installation` is the reader App's installation, when already known.
    pub async fn count(
        &self,
        gh: &GitHub,
        org_id: u64,
        org_login: &str,
        installation: Option<u64>,
    ) -> Option<u64> {
        self.counts
            .optionally_get_with(org_id, async {
                match lookup(gh, org_login, installation).await {
                    Ok(count) => count,
                    Err(e) => {
                        log::warn!(org_id = org_id, error:% = crate::log_chain::LogChain(&e); "counting members failed; treating the organisation as free");
                        None
                    }
                }
            })
            .await
    }

    /// Drops an organisation's count after a member joined or left, so it is taken again from GitHub when next
    /// needed; dropping it again changes nothing.
    pub async fn forget(&self, org_id: u64) {
        self.counts.invalidate(&org_id).await;
    }
}

async fn lookup(
    gh: &GitHub,
    org_login: &str,
    installation: Option<u64>,
) -> Result<Option<u64>, GitHubError> {
    let installation = match installation {
        Some(id) => id,
        None => match gh.org_installation(AppKind::Reader, org_login).await? {
            Some(installation) => installation.id,
            None => return Ok(None),
        },
    };
    let token = gh.installation_token(AppKind::Reader, installation).await?;
    Ok(Some(gh.org_member_count(&token, org_login).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_membership_change_drops_the_count_however_often_it_arrives() {
        let members = Members::default();
        members.counts.insert(1, 7).await;
        members.counts.insert(2, 3).await;

        members.forget(1).await;
        members.forget(1).await;

        assert_eq!(members.counts.get(&1).await, None);
        assert_eq!(members.counts.get(&2).await, Some(3));
    }
}
