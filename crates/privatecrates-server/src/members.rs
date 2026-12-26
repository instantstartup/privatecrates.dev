//! Organisation member counts, which decide whether an organisation is free (docs/website-api.md).
//!
//! Counted with the reader App's installation token, which may read members, and cached for a day. The
//! `organization` webhooks drop a cached count as members join and leave, so the next read counts again; every
//! count is taken again from GitHub at least daily.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::github::{AppKind, GitHub, GitHubError};

/// How long a count is kept.
pub const COUNT_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Expires each count a day after it was taken from GitHub.
struct CountExpiry;

impl moka::Expiry<(u64, u64), u64> for CountExpiry {
    fn expire_after_create(
        &self,
        _key: &(u64, u64),
        _count: &u64,
        _at: Instant,
    ) -> Option<Duration> {
        Some(COUNT_TTL)
    }
}

pub struct Members {
    /// (GitHub organisation ID, its generation) → its number of members.
    counts: moka::future::Cache<(u64, u64), u64>,
    /// GitHub organisation ID → how many times its count was forgotten; missing is 0. Never evicted, since losing
    /// an entry would make an older generation's count readable again; it holds one entry per organisation that
    /// had a membership event while the server ran.
    generations: Mutex<HashMap<u64, u64>>,
}

impl Default for Members {
    fn default() -> Self {
        Self {
            counts: moka::future::Cache::builder()
                .max_capacity(100_000)
                .expire_after(CountExpiry)
                .build(),
            generations: Mutex::default(),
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
        let generation = self.generation(org_id);
        self.counts
            .optionally_get_with((org_id, generation), async {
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
    /// needed; dropping it again changes nothing. A count already being taken when it is called is not kept for
    /// later reads.
    pub async fn forget(&self, org_id: u64) {
        let old = {
            let mut generations = self.generations.lock().expect("no panic while held");
            let generation = generations.entry(org_id).or_default();
            let old = *generation;
            *generation += 1;
            old
        };
        self.counts.invalidate(&(org_id, old)).await;
    }

    /// The generation an organisation's count is read and kept under.
    fn generation(&self, org_id: u64) -> u64 {
        let generations = self.generations.lock().expect("no panic while held");
        generations.get(&org_id).copied().unwrap_or(0)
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
    use crate::github::tests::client;
    use privatecrates_testkit::FakeGitHub;

    #[tokio::test]
    async fn a_membership_change_drops_the_count_however_often_it_arrives() {
        let members = Members::default();
        members.counts.insert((1, 0), 7).await;
        members.counts.insert((2, 0), 3).await;

        members.forget(1).await;
        members.forget(1).await;

        assert_eq!(members.counts.get(&(1, 0)).await, None);
        assert_eq!(members.generation(1), 2);
        assert_eq!(members.counts.get(&(2, 0)).await, Some(3));
    }

    #[tokio::test]
    async fn a_count_taken_while_a_member_joins_is_not_kept() {
        let fake = FakeGitHub::start().await;
        let org = fake.add_org("acme", "acme");
        fake.add_org_members(&org, 2);
        let gh = client(&fake);
        let members = Members::default();
        let count = || members.count(&gh, org.id, &org.login, Some(org.reader_installation));
        let path = format!("/orgs/{}/members", org.login);
        let lookups = || fake.calls().iter().filter(|c| c.contains(&path)).count();
        let hold = fake.hold(&path);

        let (a, b) = tokio::join!(count(), async {
            hold.until_held(1).await;
            members.forget(org.id).await;
            let mut b = std::pin::pin!(count());
            // B starts before A's lookup can finish.
            assert!(futures_util::FutureExt::now_or_never(&mut b).is_none());
            hold.release();
            b.await
        });

        assert!(a.is_some() && b == a, "{a:?} {b:?}");
        assert_eq!(
            lookups(),
            2,
            "the count asked for after forget was taken again"
        );
        assert_eq!(count().await, b);
        assert_eq!(lookups(), 2, "the new count is kept");
    }
}
