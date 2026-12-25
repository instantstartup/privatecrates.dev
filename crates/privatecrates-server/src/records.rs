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

/// Why the server judged an index file's blob as it did (`index_blobs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexBlobSource {
    /// The server committed it.
    Written,
    /// Our storage App's verified commit wrote it, before the server recorded its writes.
    History,
    /// Its history could not vouch for it.
    Refused,
}

impl IndexBlobSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Written => "written",
            Self::History => "history",
            Self::Refused => "refused",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [Self::Written, Self::History, Self::Refused]
            .into_iter()
            .find(|s| s.as_str() == text)
    }
}

/// The key of an index blob's row: names no crate, as the path alone would.
fn index_blob_fingerprint(repo_id: u64, path: &str, sha: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(format!("{repo_id}\0{path}\0{sha}")).into()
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

/// The organisation holding a registry name, and when it stopped using PrivateCrates, if it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Holder {
    pub org_id: u64,
    pub left_at: Option<OffsetDateTime>,
}

/// Holders, by organisation ID, whose use of PrivateCrates changed: those that `left` now, those that came `back`, and
/// those whose rows are `freed`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lapse {
    pub left: Vec<u64>,
    pub back: Vec<u64>,
    pub freed: Vec<u64>,
}

impl Lapse {
    pub fn is_empty(&self) -> bool {
        self.left.is_empty() && self.back.is_empty() && self.freed.is_empty()
    }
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

    /// Which organisation holds each registry name: slug → its holder.
    async fn slug_holders(&self) -> Result<HashMap<String, Holder>, RecordsError>;

    /// Applies `changes` in order, all or none: each organisation's earlier row goes and its new one is added, as
    /// using PrivateCrates. A slug another organisation holds is refused with [`RecordsError::SlugHeld`], and nothing
    /// is changed.
    async fn set_slug_holders(&self, changes: &[HolderChange]) -> Result<(), RecordsError>;

    /// Applies `lapse`, all or none: each holder that left is recorded as leaving at `now` unless it had left
    /// already, each that came back as using PrivateCrates, and each freed holder's row is deleted, with its index
    /// blobs' rows. Applying it again changes nothing.
    async fn record_lapse(&self, lapse: &Lapse, now: OffsetDateTime) -> Result<(), RecordsError>;

    /// How the blob `sha` at the index path `path` of storage repository `repo_id` was judged, if it was.
    async fn index_blob(
        &self,
        repo_id: u64,
        path: &str,
        sha: &str,
    ) -> Result<Option<IndexBlobSource>, RecordsError>;

    /// Records how an index blob of organisation `org_id`'s storage repository was judged. [`IndexBlobSource::Written`]
    /// replaces any earlier verdict, since the server wrote those exact bytes; the others never replace one. The row
    /// goes when [`Records::record_lapse`] frees the organisation.
    async fn record_index_blob(
        &self,
        org_id: u64,
        repo_id: u64,
        path: &str,
        sha: &str,
        source: IndexBlobSource,
    ) -> Result<(), RecordsError>;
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

    async fn slug_holders(&self) -> Result<HashMap<String, Holder>, RecordsError> {
        let rows = sqlx::query("select slug, org_id, left_at from slug_holders")
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get("slug")?,
                    Holder {
                        org_id: row.try_get::<i64, _>("org_id")?.cast_unsigned(),
                        left_at: row.try_get("left_at")?,
                    },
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

    async fn record_lapse(&self, lapse: &Lapse, now: OffsetDateTime) -> Result<(), RecordsError> {
        let ids = |orgs: &[u64]| -> Vec<i64> { orgs.iter().map(|o| o.cast_signed()).collect() };
        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            "update slug_holders set left_at = $1 where org_id = any($2) and left_at is null",
        )
        .bind(now)
        .bind(ids(&lapse.left))
        .execute(&mut *transaction)
        .await?;
        sqlx::query("update slug_holders set left_at = null where org_id = any($1)")
            .bind(ids(&lapse.back))
            .execute(&mut *transaction)
            .await?;
        sqlx::query("delete from slug_holders where org_id = any($1)")
            .bind(ids(&lapse.freed))
            .execute(&mut *transaction)
            .await?;
        sqlx::query("delete from index_blobs where org_id = any($1)")
            .bind(ids(&lapse.freed))
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn index_blob(
        &self,
        repo_id: u64,
        path: &str,
        sha: &str,
    ) -> Result<Option<IndexBlobSource>, RecordsError> {
        let row = sqlx::query("select source from index_blobs where fingerprint = $1")
            .bind(index_blob_fingerprint(repo_id, path, sha).as_slice())
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let source: String = row.try_get("source")?;
        IndexBlobSource::parse(&source).map(Some).ok_or_else(|| {
            sqlx::Error::Decode(format!("an index blob's source is {source:?}").into()).into()
        })
    }

    async fn record_index_blob(
        &self,
        org_id: u64,
        repo_id: u64,
        path: &str,
        sha: &str,
        source: IndexBlobSource,
    ) -> Result<(), RecordsError> {
        // A blob the registry wrote itself outranks any earlier verdict on the same bytes; a
        // verdict from history never overwrites one already made.
        let sql = match source {
            IndexBlobSource::Written => {
                "insert into index_blobs (fingerprint, org_id, source) values ($1, $2, $3) \
                 on conflict (fingerprint) do update \
                 set org_id = excluded.org_id, source = excluded.source, recorded_at = now()"
            }
            IndexBlobSource::History | IndexBlobSource::Refused => {
                "insert into index_blobs (fingerprint, org_id, source) values ($1, $2, $3) \
                 on conflict (fingerprint) do nothing"
            }
        };
        sqlx::query(sql)
            .bind(index_blob_fingerprint(repo_id, path, sha).as_slice())
            .bind(org_id.cast_signed())
            .bind(source.as_str())
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

/// In memory, for tests and local development without `DATABASE_URL`. Lost at every restart.
#[derive(Default)]
pub struct Memory {
    rows: Mutex<Vec<Accepted>>,
    verified: Mutex<std::collections::HashSet<[u8; 32]>>,
    holders: Mutex<HashMap<String, Holder>>,
    /// Fingerprint → the organisation owning the storage repository, and the verdict.
    index_blobs: Mutex<HashMap<[u8; 32], (u64, IndexBlobSource)>>,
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

    async fn slug_holders(&self) -> Result<HashMap<String, Holder>, RecordsError> {
        Ok(self.holders.lock().await.clone())
    }

    async fn set_slug_holders(&self, changes: &[HolderChange]) -> Result<(), RecordsError> {
        let mut holders = self.holders.lock().await;
        // Changed on a copy, kept only when every change applies, as the database's transaction does.
        let mut changed = holders.clone();
        for change in changes {
            changed.retain(|_, holder| holder.org_id != change.org_id);
            if changed.contains_key(&change.slug) {
                return Err(RecordsError::SlugHeld);
            }
            changed.insert(
                change.slug.clone(),
                Holder {
                    org_id: change.org_id,
                    left_at: None,
                },
            );
        }
        *holders = changed;
        Ok(())
    }

    async fn record_lapse(&self, lapse: &Lapse, now: OffsetDateTime) -> Result<(), RecordsError> {
        let mut holders = self.holders.lock().await;
        holders.retain(|_, holder| !lapse.freed.contains(&holder.org_id));
        self.index_blobs
            .lock()
            .await
            .retain(|_, (org_id, _)| !lapse.freed.contains(org_id));
        for holder in holders.values_mut() {
            if lapse.left.contains(&holder.org_id) {
                holder.left_at.get_or_insert(now);
            }
            if lapse.back.contains(&holder.org_id) {
                holder.left_at = None;
            }
        }
        Ok(())
    }

    async fn index_blob(
        &self,
        repo_id: u64,
        path: &str,
        sha: &str,
    ) -> Result<Option<IndexBlobSource>, RecordsError> {
        let key = index_blob_fingerprint(repo_id, path, sha);
        Ok(self
            .index_blobs
            .lock()
            .await
            .get(&key)
            .map(|&(_, source)| source))
    }

    async fn record_index_blob(
        &self,
        org_id: u64,
        repo_id: u64,
        path: &str,
        sha: &str,
        source: IndexBlobSource,
    ) -> Result<(), RecordsError> {
        let key = index_blob_fingerprint(repo_id, path, sha);
        let mut blobs = self.index_blobs.lock().await;
        match source {
            IndexBlobSource::Written => {
                blobs.insert(key, (org_id, source));
            }
            IndexBlobSource::History | IndexBlobSource::Refused => {
                blobs.entry(key).or_insert((org_id, source));
            }
        }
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

    /// Which organisation holds each registry name in `records`.
    async fn held(records: &Memory) -> HashMap<String, u64> {
        records
            .slug_holders()
            .await
            .unwrap()
            .into_iter()
            .map(|(slug, holder)| (slug, holder.org_id))
            .collect()
    }

    #[tokio::test]
    async fn an_index_blobs_verdict_is_kept_unless_the_server_writes_it() {
        use IndexBlobSource::{History, Refused, Written};
        // (earlier verdict, new verdict, verdict kept)
        for (earlier, new, kept) in [
            (None, Refused, Refused),
            (None, History, History),
            (None, Written, Written),
            (Some(Refused), Written, Written),
            (Some(History), Written, Written),
            (Some(Refused), History, Refused),
            (Some(History), Refused, History),
            (Some(Written), Refused, Written),
            (Some(Written), History, Written),
        ] {
            let records = Memory::default();
            if let Some(earlier) = earlier {
                records
                    .record_index_blob(7, 1, "index/a", "s1", earlier)
                    .await
                    .unwrap();
            }
            records
                .record_index_blob(7, 1, "index/a", "s1", new)
                .await
                .unwrap();
            assert_eq!(
                records.index_blob(1, "index/a", "s1").await.unwrap(),
                Some(kept),
                "{earlier:?} then {new:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_index_blobs_verdict_is_keyed_by_repository_path_and_blob() {
        let records = Memory::default();
        records
            .record_index_blob(7, 1, "index/a", "s1", IndexBlobSource::Written)
            .await
            .unwrap();
        for (repo, path, sha, found) in [
            (1, "index/a", "s1", Some(IndexBlobSource::Written)),
            (2, "index/a", "s1", None),
            (1, "index/b", "s1", None),
            (1, "index/a", "s2", None),
        ] {
            assert_eq!(
                records.index_blob(repo, path, sha).await.unwrap(),
                found,
                "{repo} {path} {sha}"
            );
        }
    }

    #[tokio::test]
    async fn a_freed_organisations_index_blobs_go_with_it() {
        let records = Memory::default();
        // (organisation, storage repository)
        for (org_id, repo_id) in [(1, 10), (2, 20)] {
            records
                .record_index_blob(org_id, repo_id, "index/a", "s1", IndexBlobSource::Written)
                .await
                .unwrap();
        }
        let lapse = Lapse {
            freed: vec![1],
            ..Lapse::default()
        };
        records
            .record_lapse(&lapse, OffsetDateTime::UNIX_EPOCH)
            .await
            .unwrap();
        assert_eq!(records.index_blob(10, "index/a", "s1").await.unwrap(), None);
        assert_eq!(
            records.index_blob(20, "index/a", "s1").await.unwrap(),
            Some(IndexBlobSource::Written)
        );
    }

    #[test]
    fn index_blob_sources_read_back_as_written() {
        for source in [
            IndexBlobSource::Written,
            IndexBlobSource::History,
            IndexBlobSource::Refused,
        ] {
            assert_eq!(IndexBlobSource::parse(source.as_str()), Some(source));
        }
        assert_eq!(IndexBlobSource::parse("trusted"), None);
    }

    #[tokio::test]
    async fn lapse_marks_clears_and_frees() {
        let records = Memory::default();
        records
            .set_slug_holders(&[hold("acme", 1), hold("globex", 2)])
            .await
            .unwrap();
        let left = OffsetDateTime::UNIX_EPOCH;
        let later = left + time::Duration::days(1);
        let leaving = |orgs: &[u64]| Lapse {
            left: orgs.to_vec(),
            ..Lapse::default()
        };

        // Leaving again keeps the time it first left.
        records.record_lapse(&leaving(&[1, 2]), left).await.unwrap();
        records.record_lapse(&leaving(&[1]), later).await.unwrap();
        let found = records.slug_holders().await.unwrap();
        assert_eq!(found["acme"].left_at, Some(left));
        assert_eq!(found["globex"].left_at, Some(left));

        let lapse = Lapse {
            left: Vec::new(),
            back: vec![2],
            freed: vec![1],
        };
        records.record_lapse(&lapse, later).await.unwrap();
        records.record_lapse(&lapse, later).await.unwrap();
        assert_eq!(
            records.slug_holders().await.unwrap(),
            HashMap::from([(
                "globex".to_owned(),
                Holder {
                    org_id: 2,
                    left_at: None
                }
            )])
        );

        // A freed name is another organisation's to take.
        records.set_slug_holders(&[hold("acme", 3)]).await.unwrap();
        assert_eq!(held(&records).await, holders(&[("acme", 3), ("globex", 2)]));
    }

    #[tokio::test]
    async fn slug_holders_are_set_moved_and_never_shared() {
        let records = Memory::default();
        assert_eq!(held(&records).await, holders(&[]));

        records
            .set_slug_holders(&[hold("acme", 1), hold("globex", 2)])
            .await
            .unwrap();
        assert_eq!(held(&records).await, holders(&[("acme", 1), ("globex", 2)]));

        // An organisation's row moves: its old slug is free for another in the same change.
        records
            .set_slug_holders(&[hold("acme-2", 1), hold("acme", 3)])
            .await
            .unwrap();
        assert_eq!(
            held(&records).await,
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
            held(&records).await,
            holders(&[("acme-2", 1), ("globex", 2), ("acme", 3)])
        );
    }
}
