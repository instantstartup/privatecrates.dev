//! Our own records (docs/preview.md §2): which organisation admin accepted which version of the terms, and when;
//! fingerprints of provenance the compliance dashboard has verified; and which organisation holds each registry name.
//!
//! Everything else PrivateCrates knows comes from GitHub or Stripe. Acceptances are the exception: they are our
//! evidence, so they are kept in our own Postgres rather than in the customer's storage repository, which the
//! customer can delete or stop us reading. So are the slug holders: a storage repository's settings say which registry
//! name its organisation wants, and only this record says which organisation has it.
//!
//! The acceptances are append-only: nothing here updates or deletes one. The first acceptance of a version by an
//! organisation is kept, and a later one is a no-op.

use std::{collections::HashMap, time::Duration};

use apollo_errors::Error;
use async_trait::async_trait;
use miette::Diagnostic;
use privatecrates_common::TERMS_VERSION;
use sqlx::{PgPool, Row, postgres::PgPoolOptions};
use time::OffsetDateTime;
use tokio::sync::Mutex;

/// How long the answer to "has this organisation accepted the current terms?" is kept.
const ACCEPTED_TTL: Duration = Duration::from_secs(60);

/// sqlx's errors already write their own cause in their Display, so each is held as text of this error, not as its
/// `source()`: `LogChain` ends here rather than walk into sqlx's chain and write that cause twice.
#[derive(Debug, Error, Diagnostic)]
pub enum RecordsError {
    #[error("the database failed: {error}")]
    #[diagnostic(code(records::database))]
    Database { error: sqlx::Error },
    #[error("migrating the database failed: {error}")]
    #[diagnostic(code(records::migrate))]
    Migrate { error: sqlx::migrate::MigrateError },
    /// Names neither the slug nor the organisation: the log must carry neither.
    #[error("a registry name is already held by another organisation")]
    #[diagnostic(code(records::slug_held))]
    SlugHeld,
}

impl From<sqlx::Error> for RecordsError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database { error }
    }
}

impl From<sqlx::migrate::MigrateError> for RecordsError {
    fn from(error: sqlx::migrate::MigrateError) -> Self {
        Self::Migrate { error }
    }
}

/// How the admin accepted: the website's sign-in cookie, or the CLI's bearer token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Website,
    Cli,
}

impl Via {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Website => "website",
            Self::Cli => "cli",
        }
    }
}

/// An acceptance to record.
pub struct Acceptance<'a> {
    pub org_id: u64,
    pub org_login: &'a str,
    pub user_id: u64,
    pub user_login: &'a str,
    pub version: &'a str,
    pub via: Via,
    /// The exact words the admin accepted.
    pub statement: &'a str,
}

/// A recorded acceptance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    pub org_id: u64,
    pub org_login: String,
    pub user_id: u64,
    pub user_login: String,
    pub version: String,
    pub accepted_at: OffsetDateTime,
    /// `website` or `cli`.
    pub via: String,
    pub statement: String,
}

/// An organisation now holds `slug`, in place of any registry name it held before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HolderChange {
    pub slug: String,
    pub org_id: u64,
}

/// The words an admin accepts, recorded with the acceptance.
pub fn statement(version: &str, org_login: &str) -> String {
    format!("I have read and accept the PrivateCrates terms ({version}) on behalf of {org_login}")
}

#[async_trait]
pub trait Records: Send + Sync {
    /// Brings the schema up to date; run at start-up. Also starts on a database a newer build migrated, ignoring the
    /// applied migrations this build does not know, so that a rollback needs no hand-run SQL.
    async fn migrate(&self) -> Result<(), RecordsError>;

    /// Records an acceptance, unless the organisation has accepted that version already. Returns whether it was
    /// recorded.
    async fn accept(&self, acceptance: &Acceptance<'_>) -> Result<bool, RecordsError>;

    /// The organisation's acceptance of a version, if any.
    async fn acceptance(
        &self,
        org_id: u64,
        version: &str,
    ) -> Result<Option<Accepted>, RecordsError>;

    /// Whether the compliance dashboard has verified the provenance this fingerprint stands for
    /// (`compliance::provenance_fingerprint`).
    async fn provenance_verified(&self, fingerprint: &[u8; 32]) -> Result<bool, RecordsError>;

    /// Notes that the provenance this fingerprint stands for verified.
    async fn record_provenance_verified(&self, fingerprint: &[u8; 32]) -> Result<(), RecordsError>;

    /// Which organisation holds each registry name: slug → GitHub organisation ID.
    async fn slug_holders(&self) -> Result<HashMap<String, u64>, RecordsError>;

    /// Applies `changes` in order, all or none: each organisation's earlier row goes and its new one is added. A slug
    /// another organisation holds is refused with [`RecordsError::SlugHeld`], and nothing is changed.
    async fn set_slug_holders(&self, changes: &[HolderChange]) -> Result<(), RecordsError>;
}

/// Postgres (`DATABASE_URL`).
pub struct Postgres {
    pool: PgPool,
}

impl Postgres {
    /// Connects on first use, so that start-up does not depend on the order in which services come up.
    pub fn connect_lazy(url: &str) -> Result<Self, RecordsError> {
        Ok(Self {
            pool: PgPoolOptions::new()
                .max_connections(5)
                .acquire_timeout(Duration::from_secs(10))
                .connect_lazy(url)?,
        })
    }
}

#[async_trait]
impl Records for Postgres {
    async fn migrate(&self) -> Result<(), RecordsError> {
        let mut migrator = sqlx::migrate!();
        migrator.set_ignore_missing(true);
        migrator.run(&self.pool).await?;
        Ok(())
    }

    async fn accept(&self, a: &Acceptance<'_>) -> Result<bool, RecordsError> {
        let result = sqlx::query(
            "insert into terms_acceptances (org_id, org_login, user_id, user_login, version, via, statement) \
             values ($1, $2, $3, $4, $5, $6, $7) \
             on conflict (org_id, version) do nothing",
        )
        // GitHub IDs fit in a bigint; the cast round-trips every u64 all the same.
        .bind(a.org_id.cast_signed())
        .bind(a.org_login)
        .bind(a.user_id.cast_signed())
        .bind(a.user_login)
        .bind(a.version)
        .bind(a.via.as_str())
        .bind(a.statement)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    async fn acceptance(
        &self,
        org_id: u64,
        version: &str,
    ) -> Result<Option<Accepted>, RecordsError> {
        let row = sqlx::query(
            "select org_id, org_login, user_id, user_login, version, accepted_at, via, statement \
             from terms_acceptances where org_id = $1 and version = $2",
        )
        .bind(org_id.cast_signed())
        .bind(version)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(Accepted {
            org_id: row.try_get::<i64, _>("org_id")?.cast_unsigned(),
            org_login: row.try_get("org_login")?,
            user_id: row.try_get::<i64, _>("user_id")?.cast_unsigned(),
            user_login: row.try_get("user_login")?,
            version: row.try_get("version")?,
            accepted_at: row.try_get("accepted_at")?,
            via: row.try_get("via")?,
            statement: row.try_get("statement")?,
        }))
    }

    async fn provenance_verified(&self, fingerprint: &[u8; 32]) -> Result<bool, RecordsError> {
        let row = sqlx::query("select 1 from provenance_verdicts where fingerprint = $1")
            .bind(fingerprint.as_slice())
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.is_some())
    }

    async fn record_provenance_verified(&self, fingerprint: &[u8; 32]) -> Result<(), RecordsError> {
        sqlx::query(
            "insert into provenance_verdicts (fingerprint) values ($1) on conflict do nothing",
        )
        .bind(fingerprint.as_slice())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn slug_holders(&self) -> Result<HashMap<String, u64>, RecordsError> {
        let rows = sqlx::query("select slug, org_id from slug_holders")
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get("slug")?,
                    row.try_get::<i64, _>("org_id")?.cast_unsigned(),
                ))
            })
            .collect()
    }

    async fn set_slug_holders(&self, changes: &[HolderChange]) -> Result<(), RecordsError> {
        let mut transaction = self.pool.begin().await?;
        for change in changes {
            sqlx::query("delete from slug_holders where org_id = $1")
                .bind(change.org_id.cast_signed())
                .execute(&mut *transaction)
                .await?;
            sqlx::query("insert into slug_holders (slug, org_id) values ($1, $2)")
                .bind(&change.slug)
                .bind(change.org_id.cast_signed())
                .execute(&mut *transaction)
                .await
                .map_err(|error| match error.as_database_error() {
                    Some(e) if e.is_unique_violation() => RecordsError::SlugHeld,
                    _ => error.into(),
                })?;
        }
        // Dropped uncommitted on any error above, which rolls every change back.
        transaction.commit().await?;
        Ok(())
    }
}

/// In memory, for tests and local development without `DATABASE_URL`. Lost at every restart.
#[derive(Default)]
pub struct Memory {
    rows: Mutex<Vec<Accepted>>,
    verified: Mutex<std::collections::HashSet<[u8; 32]>>,
    holders: Mutex<HashMap<String, u64>>,
}

#[async_trait]
impl Records for Memory {
    async fn migrate(&self) -> Result<(), RecordsError> {
        Ok(())
    }

    async fn accept(&self, a: &Acceptance<'_>) -> Result<bool, RecordsError> {
        let mut rows = self.rows.lock().await;
        if rows
            .iter()
            .any(|r| r.org_id == a.org_id && r.version == a.version)
        {
            return Ok(false);
        }
        rows.push(Accepted {
            org_id: a.org_id,
            org_login: a.org_login.to_owned(),
            user_id: a.user_id,
            user_login: a.user_login.to_owned(),
            version: a.version.to_owned(),
            accepted_at: OffsetDateTime::now_utc(),
            via: a.via.as_str().to_owned(),
            statement: a.statement.to_owned(),
        });
        Ok(true)
    }

    async fn acceptance(
        &self,
        org_id: u64,
        version: &str,
    ) -> Result<Option<Accepted>, RecordsError> {
        Ok(self
            .rows
            .lock()
            .await
            .iter()
            .find(|r| r.org_id == org_id && r.version == version)
            .cloned())
    }

    async fn provenance_verified(&self, fingerprint: &[u8; 32]) -> Result<bool, RecordsError> {
        Ok(self.verified.lock().await.contains(fingerprint))
    }

    async fn record_provenance_verified(&self, fingerprint: &[u8; 32]) -> Result<(), RecordsError> {
        self.verified.lock().await.insert(*fingerprint);
        Ok(())
    }

    async fn slug_holders(&self) -> Result<HashMap<String, u64>, RecordsError> {
        Ok(self.holders.lock().await.clone())
    }

    async fn set_slug_holders(&self, changes: &[HolderChange]) -> Result<(), RecordsError> {
        let mut holders = self.holders.lock().await;
        // Changed on a copy, kept only when every change applies, as the database's transaction does.
        let mut changed = holders.clone();
        for change in changes {
            changed.retain(|_, org_id| *org_id != change.org_id);
            if changed.contains_key(&change.slug) {
                return Err(RecordsError::SlugHeld);
            }
            changed.insert(change.slug.clone(), change.org_id);
        }
        *holders = changed;
        Ok(())
    }
}

/// The terms acceptances, with a short cache of which organisations accepted the current version.
pub struct Terms {
    records: Box<dyn Records>,
    /// GitHub organisation ID → whether it accepted [`TERMS_VERSION`].
    accepted: moka::future::Cache<u64, bool>,
}

impl Terms {
    pub fn new(records: Box<dyn Records>) -> Self {
        Self {
            records,
            accepted: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(ACCEPTED_TTL)
                .build(),
        }
    }

    pub fn records(&self) -> &dyn Records {
        self.records.as_ref()
    }

    /// Whether the organisation accepted the current terms. A failed lookup is logged and answers `false`
    /// (uncached): an admin asked to accept again records nothing new.
    pub async fn accepted(&self, org_id: u64) -> bool {
        self.accepted
            .optionally_get_with(org_id, async {
                match self.records.acceptance(org_id, TERMS_VERSION).await {
                    Ok(accepted) => Some(accepted.is_some()),
                    Err(e) => {
                        log::warn!(org_id = org_id, error:% = crate::log_chain::LogChain(&e); "looking up the terms acceptance failed");
                        None
                    }
                }
            })
            .await
            .unwrap_or(false)
    }

    /// Records an acceptance; the first one of each version is kept.
    pub async fn accept(&self, acceptance: &Acceptance<'_>) -> Result<(), RecordsError> {
        let recorded = self.records.accept(acceptance).await?;
        self.accepted.invalidate(&acceptance.org_id).await;
        log::info!(org_id = acceptance.org_id, user_id = acceptance.user_id, version:% = acceptance.version, via = acceptance.via.as_str(), recorded = recorded; "terms accepted");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_chain::LogChain;

    #[test]
    fn a_database_error_logs_its_cause_once() {
        let e = RecordsError::from(sqlx::Error::Configuration("cause-text".into()));
        let logged = LogChain(&e).to_string();
        assert!(logged.starts_with("the database failed: "), "{logged}");
        assert_eq!(logged.matches("cause-text").count(), 1, "{logged}");
        assert!(std::error::Error::source(&e).is_none());
    }

    fn hold(slug: &str, org_id: u64) -> HolderChange {
        HolderChange {
            slug: slug.into(),
            org_id,
        }
    }

    fn holders(pairs: &[(&str, u64)]) -> HashMap<String, u64> {
        pairs.iter().map(|&(s, o)| (s.to_owned(), o)).collect()
    }

    #[tokio::test]
    async fn slug_holders_are_set_moved_and_never_shared() {
        let records = Memory::default();
        assert_eq!(records.slug_holders().await.unwrap(), holders(&[]));

        records
            .set_slug_holders(&[hold("acme", 1), hold("globex", 2)])
            .await
            .unwrap();
        assert_eq!(
            records.slug_holders().await.unwrap(),
            holders(&[("acme", 1), ("globex", 2)])
        );

        // An organisation's row moves: its old slug is free for another in the same change.
        records
            .set_slug_holders(&[hold("acme-2", 1), hold("acme", 3)])
            .await
            .unwrap();
        assert_eq!(
            records.slug_holders().await.unwrap(),
            holders(&[("acme-2", 1), ("globex", 2), ("acme", 3)])
        );

        // A slug another organisation holds is refused, and the changes before it in the batch are not kept.
        let refused = records
            .set_slug_holders(&[hold("initech", 4), hold("globex", 1)])
            .await;
        assert!(
            matches!(refused, Err(RecordsError::SlugHeld)),
            "{refused:?}"
        );
        assert_eq!(
            records.slug_holders().await.unwrap(),
            holders(&[("acme-2", 1), ("globex", 2), ("acme", 3)])
        );
    }
}
