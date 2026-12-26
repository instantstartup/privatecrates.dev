//! Our own records (docs/preview.md §2): which organisation admin accepted which version of the terms, and when;
//! fingerprints of provenance the compliance dashboard has verified; which organisation holds each registry name; and
//! which repository holds each organisation's crates.
//!
//! Everything else PrivateCrates knows comes from GitHub or Stripe. Acceptances are the exception: they are our
//! evidence, so they are kept in our own Postgres rather than in the customer's storage repository, which the
//! customer can delete or stop us reading. So are the slug holders: a storage repository's settings say which registry
//! name its organisation wants, and only this record says which organisation has it. So is the storage repository
//! holding an organisation's crates: the storage App's installation says which repository it sees now, and only this
//! record says that the crates are in another.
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

/// Why the server judged an index file's blob as it did (`index_heads`).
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

/// The key of an index file's row: names no crate, as the path alone would.
fn index_head_fingerprint(repo_id: u64, path: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(format!("{repo_id}\0{path}")).into()
}

/// What the server knows of one index file (`index_heads`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexHead {
    /// The blob last committed or judged there; `None` while the server has only started commits there.
    pub blob: Option<IndexBlob>,
    /// The blob of a commit the server started there whose outcome it has not recorded.
    pub pending_sha: Option<String>,
}

/// A blob the server committed or judged at an index path, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexBlob {
    pub sha: String,
    pub source: IndexBlobSource,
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

/// An organisation now holds `slug`, beside any registry name it held before.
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

/// The storage repository holding an organisation's crates (`storage_repositories`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRepo {
    pub repo_id: u64,
    /// `owner/name`, as last recorded: GitHub keeps a repository's ID through a rename.
    pub full_name: String,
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

    /// Adds a row for each change, as using PrivateCrates, all or none. A slug already held is refused with
    /// [`RecordsError::SlugHeld`], and nothing is changed.
    async fn set_slug_holders(&self, changes: &[HolderChange]) -> Result<(), RecordsError>;

    /// Applies `lapse`, all or none: each holder that left is recorded as leaving at `now` unless it had left
    /// already, each that came back as using PrivateCrates, and each freed holder's row is deleted, with its index
    /// files' rows and its storage repository's. Applying it again changes nothing.
    async fn record_lapse(&self, lapse: &Lapse, now: OffsetDateTime) -> Result<(), RecordsError>;

    /// The storage repository holding organisation `org_id`'s crates, once recorded.
    async fn storage_repository(&self, org_id: u64) -> Result<Option<StoredRepo>, RecordsError>;

    /// Every recorded storage repository, by organisation ID.
    async fn storage_repositories(&self) -> Result<HashMap<u64, StoredRepo>, RecordsError>;

    /// Records repository `repo_id`, named `full_name`, as the one holding organisation `org_id`'s crates. The first
    /// repository recorded stays the organisation's: a later call with its ID records its new name, and one with
    /// another ID changes nothing. The row goes when [`Records::record_lapse`] frees the organisation.
    async fn record_storage_repository(
        &self,
        org_id: u64,
        repo_id: u64,
        full_name: &str,
    ) -> Result<(), RecordsError>;

    /// What the server knows of the index path `path` of storage repository `repo_id`, if anything.
    async fn index_head(&self, repo_id: u64, path: &str)
    -> Result<Option<IndexHead>, RecordsError>;

    /// Notes that the server is about to commit the blob `sha` at `path`, in place of any commit it started there
    /// before. Answers the row as it now stands. Each write of an index row is for organisation `org_id`'s storage
    /// repository, and the row goes when [`Records::record_lapse`] frees the organisation.
    async fn record_pending(
        &self,
        org_id: u64,
        repo_id: u64,
        path: &str,
        sha: &str,
    ) -> Result<IndexHead, RecordsError>;

    /// Notes that the server committed the blob `sha` at `path`: it is the one blob served there from now on.
    async fn record_committed(
        &self,
        org_id: u64,
        repo_id: u64,
        path: &str,
        sha: &str,
    ) -> Result<IndexHead, RecordsError>;

    /// As [`Records::record_committed`], but only while `sha` is the commit the server started there last, so it
    /// never overwrites a later one. Answers the row as it now stands, changed or not.
    async fn promote_pending(
        &self,
        repo_id: u64,
        path: &str,
        sha: &str,
    ) -> Result<Option<IndexHead>, RecordsError>;

    /// Drops `sha` as the commit started at `path`, once GitHub refused it, unless another was started there since.
    /// Answers the row as it now stands, changed or not.
    async fn clear_pending(
        &self,
        repo_id: u64,
        path: &str,
        sha: &str,
    ) -> Result<Option<IndexHead>, RecordsError>;

    /// Records how history judged the blob `sha` at `path` (never [`IndexBlobSource::Written`]): kept only where the
    /// server has neither committed there nor seen history vouch for a blob there. Answers the row as it now stands.
    async fn record_judged(
        &self,
        org_id: u64,
        repo_id: u64,
        path: &str,
        sha: &str,
        source: IndexBlobSource,
    ) -> Result<Option<IndexHead>, RecordsError>;
}

/// Reads an `index_heads` row returned as `blob_sha, source, pending_sha`.
fn head_from_row(row: &sqlx::postgres::PgRow) -> Result<IndexHead, RecordsError> {
    let blob = match row.try_get::<Option<String>, _>("blob_sha")? {
        None => None,
        Some(sha) => {
            let source: String = row.try_get("source")?;
            let source = IndexBlobSource::parse(&source).ok_or_else(|| {
                RecordsError::from(sqlx::Error::Decode(
                    format!("an index file's source is {source:?}").into(),
                ))
            })?;
            Some(IndexBlob { sha, source })
        }
    };
    Ok(IndexHead {
        blob,
        pending_sha: row.try_get("pending_sha")?,
    })
}

/// Reads a `storage_repositories` row returned as `repo_id, repo_full_name`.
fn stored_repo_from_row(row: &sqlx::postgres::PgRow) -> Result<StoredRepo, RecordsError> {
    Ok(StoredRepo {
        repo_id: row.try_get::<i64, _>("repo_id")?.cast_unsigned(),
        full_name: row.try_get("repo_full_name")?,
    })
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
        sqlx::query("delete from index_heads where org_id = any($1)")
            .bind(ids(&lapse.freed))
            .execute(&mut *transaction)
            .await?;
        sqlx::query("delete from storage_repositories where org_id = any($1)")
            .bind(ids(&lapse.freed))
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn storage_repository(&self, org_id: u64) -> Result<Option<StoredRepo>, RecordsError> {
        let row = sqlx::query(
            "select repo_id, repo_full_name from storage_repositories where org_id = $1",
        )
        .bind(org_id.cast_signed())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(stored_repo_from_row).transpose()
    }

    async fn storage_repositories(&self) -> Result<HashMap<u64, StoredRepo>, RecordsError> {
        let rows = sqlx::query("select org_id, repo_id, repo_full_name from storage_repositories")
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get::<i64, _>("org_id")?.cast_unsigned(),
                    stored_repo_from_row(row)?,
                ))
            })
            .collect()
    }

    async fn record_storage_repository(
        &self,
        org_id: u64,
        repo_id: u64,
        full_name: &str,
    ) -> Result<(), RecordsError> {
        sqlx::query(
            "insert into storage_repositories (org_id, repo_id, repo_full_name) values ($1, $2, $3) \
             on conflict (org_id) do update \
             set repo_full_name = excluded.repo_full_name, recorded_at = now() \
             where storage_repositories.repo_id = excluded.repo_id \
             and storage_repositories.repo_full_name is distinct from excluded.repo_full_name",
        )
        .bind(org_id.cast_signed())
        .bind(repo_id.cast_signed())
        .bind(full_name)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn index_head(
        &self,
        repo_id: u64,
        path: &str,
    ) -> Result<Option<IndexHead>, RecordsError> {
        let row = sqlx::query(
            "select blob_sha, source, pending_sha from index_heads where fingerprint = $1",
        )
        .bind(index_head_fingerprint(repo_id, path).as_slice())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(head_from_row).transpose()
    }

    async fn record_pending(
        &self,
        org_id: u64,
        repo_id: u64,
        path: &str,
        sha: &str,
    ) -> Result<IndexHead, RecordsError> {
        let row = sqlx::query(
            "insert into index_heads (fingerprint, org_id, source, pending_sha) \
             values ($1, $2, 'refused', $3) \
             on conflict (fingerprint) do update \
             set org_id = excluded.org_id, pending_sha = excluded.pending_sha, recorded_at = now() \
             returning blob_sha, source, pending_sha",
        )
        .bind(index_head_fingerprint(repo_id, path).as_slice())
        .bind(org_id.cast_signed())
        .bind(sha)
        .fetch_one(&self.pool)
        .await?;
        head_from_row(&row)
    }

    async fn record_committed(
        &self,
        org_id: u64,
        repo_id: u64,
        path: &str,
        sha: &str,
    ) -> Result<IndexHead, RecordsError> {
        let row = sqlx::query(
            "insert into index_heads (fingerprint, org_id, blob_sha, source) \
             values ($1, $2, $3, 'written') \
             on conflict (fingerprint) do update \
             set org_id = excluded.org_id, blob_sha = excluded.blob_sha, source = 'written', \
             pending_sha = null, recorded_at = now() \
             returning blob_sha, source, pending_sha",
        )
        .bind(index_head_fingerprint(repo_id, path).as_slice())
        .bind(org_id.cast_signed())
        .bind(sha)
        .fetch_one(&self.pool)
        .await?;
        head_from_row(&row)
    }

    async fn promote_pending(
        &self,
        repo_id: u64,
        path: &str,
        sha: &str,
    ) -> Result<Option<IndexHead>, RecordsError> {
        let row = sqlx::query(
            "update index_heads \
             set blob_sha = pending_sha, source = 'written', pending_sha = null, recorded_at = now() \
             where fingerprint = $1 and pending_sha = $2 \
             returning blob_sha, source, pending_sha",
        )
        .bind(index_head_fingerprint(repo_id, path).as_slice())
        .bind(sha)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => head_from_row(&row).map(Some),
            None => self.index_head(repo_id, path).await,
        }
    }

    async fn clear_pending(
        &self,
        repo_id: u64,
        path: &str,
        sha: &str,
    ) -> Result<Option<IndexHead>, RecordsError> {
        let row = sqlx::query(
            "update index_heads set pending_sha = null, recorded_at = now() \
             where fingerprint = $1 and pending_sha = $2 \
             returning blob_sha, source, pending_sha",
        )
        .bind(index_head_fingerprint(repo_id, path).as_slice())
        .bind(sha)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => head_from_row(&row).map(Some),
            None => self.index_head(repo_id, path).await,
        }
    }

    async fn record_judged(
        &self,
        org_id: u64,
        repo_id: u64,
        path: &str,
        sha: &str,
        source: IndexBlobSource,
    ) -> Result<Option<IndexHead>, RecordsError> {
        let row = sqlx::query(
            "insert into index_heads (fingerprint, org_id, blob_sha, source) \
             values ($1, $2, $3, $4) \
             on conflict (fingerprint) do update \
             set blob_sha = excluded.blob_sha, source = excluded.source, recorded_at = now() \
             where index_heads.source = 'refused' \
             returning blob_sha, source, pending_sha",
        )
        .bind(index_head_fingerprint(repo_id, path).as_slice())
        .bind(org_id.cast_signed())
        .bind(sha)
        .bind(source.as_str())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => head_from_row(&row).map(Some),
            None => self.index_head(repo_id, path).await,
        }
    }
}

/// In memory, for tests and local development without `DATABASE_URL`. Lost at every restart.
#[derive(Default)]
pub struct Memory {
    rows: Mutex<Vec<Accepted>>,
    verified: Mutex<std::collections::HashSet<[u8; 32]>>,
    holders: Mutex<HashMap<String, Holder>>,
    /// Fingerprint → the organisation owning the storage repository, and the row.
    index_heads: Mutex<HashMap<[u8; 32], (u64, IndexHead)>>,
    /// Organisation ID → its storage repository.
    storage_repos: Mutex<HashMap<u64, StoredRepo>>,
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
        self.index_heads
            .lock()
            .await
            .retain(|_, (org_id, _)| !lapse.freed.contains(org_id));
        self.storage_repos
            .lock()
            .await
            .retain(|org_id, _| !lapse.freed.contains(org_id));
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

    async fn storage_repository(&self, org_id: u64) -> Result<Option<StoredRepo>, RecordsError> {
        Ok(self.storage_repos.lock().await.get(&org_id).cloned())
    }

    async fn storage_repositories(&self) -> Result<HashMap<u64, StoredRepo>, RecordsError> {
        Ok(self.storage_repos.lock().await.clone())
    }

    async fn record_storage_repository(
        &self,
        org_id: u64,
        repo_id: u64,
        full_name: &str,
    ) -> Result<(), RecordsError> {
        let mut repos = self.storage_repos.lock().await;
        let stored = repos.entry(org_id).or_insert_with(|| StoredRepo {
            repo_id,
            full_name: full_name.to_owned(),
        });
        if stored.repo_id == repo_id {
            full_name.clone_into(&mut stored.full_name);
        }
        Ok(())
    }

    async fn index_head(
        &self,
        repo_id: u64,
        path: &str,
    ) -> Result<Option<IndexHead>, RecordsError> {
        let key = index_head_fingerprint(repo_id, path);
        Ok(self
            .index_heads
            .lock()
            .await
            .get(&key)
            .map(|(_, head)| head.clone()))
    }

    async fn record_pending(
        &self,
        org_id: u64,
        repo_id: u64,
        path: &str,
        sha: &str,
    ) -> Result<IndexHead, RecordsError> {
        let key = index_head_fingerprint(repo_id, path);
        let mut heads = self.index_heads.lock().await;
        let (owner, head) = heads
            .entry(key)
            .or_insert_with(|| (org_id, IndexHead::default()));
        *owner = org_id;
        head.pending_sha = Some(sha.to_owned());
        Ok(head.clone())
    }

    async fn record_committed(
        &self,
        org_id: u64,
        repo_id: u64,
        path: &str,
        sha: &str,
    ) -> Result<IndexHead, RecordsError> {
        let head = written(sha);
        let key = index_head_fingerprint(repo_id, path);
        self.index_heads
            .lock()
            .await
            .insert(key, (org_id, head.clone()));
        Ok(head)
    }

    async fn promote_pending(
        &self,
        repo_id: u64,
        path: &str,
        sha: &str,
    ) -> Result<Option<IndexHead>, RecordsError> {
        let key = index_head_fingerprint(repo_id, path);
        let mut heads = self.index_heads.lock().await;
        let Some((_, head)) = heads.get_mut(&key) else {
            return Ok(None);
        };
        if head.pending_sha.as_deref() == Some(sha) {
            *head = written(sha);
        }
        Ok(Some(head.clone()))
    }

    async fn clear_pending(
        &self,
        repo_id: u64,
        path: &str,
        sha: &str,
    ) -> Result<Option<IndexHead>, RecordsError> {
        let key = index_head_fingerprint(repo_id, path);
        let mut heads = self.index_heads.lock().await;
        let Some((_, head)) = heads.get_mut(&key) else {
            return Ok(None);
        };
        if head.pending_sha.as_deref() == Some(sha) {
            head.pending_sha = None;
        }
        Ok(Some(head.clone()))
    }

    async fn record_judged(
        &self,
        org_id: u64,
        repo_id: u64,
        path: &str,
        sha: &str,
        source: IndexBlobSource,
    ) -> Result<Option<IndexHead>, RecordsError> {
        let key = index_head_fingerprint(repo_id, path);
        let mut heads = self.index_heads.lock().await;
        let (_, head) = heads
            .entry(key)
            .or_insert_with(|| (org_id, IndexHead::default()));
        let vouched = head
            .blob
            .as_ref()
            .is_some_and(|blob| blob.source != IndexBlobSource::Refused);
        if !vouched {
            head.blob = Some(IndexBlob {
                sha: sha.to_owned(),
                source,
            });
        }
        Ok(Some(head.clone()))
    }
}

/// The row of an index file whose last commit, the server's, left the blob `sha`.
fn written(sha: &str) -> IndexHead {
    IndexHead {
        blob: Some(IndexBlob {
            sha: sha.to_owned(),
            source: IndexBlobSource::Written,
        }),
        pending_sha: None,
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

    fn head(blob: Option<(&str, IndexBlobSource)>, pending: Option<&str>) -> IndexHead {
        IndexHead {
            blob: blob.map(|(sha, source)| IndexBlob {
                sha: sha.to_owned(),
                source,
            }),
            pending_sha: pending.map(str::to_owned),
        }
    }

    #[tokio::test]
    async fn a_commit_replaces_the_head_and_clears_the_pending_one() {
        use IndexBlobSource::{History, Written};
        let records = Memory::default();
        assert_eq!(
            records.record_pending(7, 1, "index/a", "s1").await.unwrap(),
            head(None, Some("s1"))
        );
        records
            .record_committed(7, 1, "index/a", "s1")
            .await
            .unwrap();
        records.record_pending(7, 1, "index/a", "s2").await.unwrap();
        assert_eq!(
            records.index_head(1, "index/a").await.unwrap(),
            Some(head(Some(("s1", Written)), Some("s2")))
        );
        // A later commit there, whatever it holds, is the head from then on.
        records
            .record_judged(7, 1, "index/b", "s1", History)
            .await
            .unwrap();
        for path in ["index/a", "index/b"] {
            records.record_committed(7, 1, path, "s3").await.unwrap();
            assert_eq!(
                records.index_head(1, path).await.unwrap(),
                Some(head(Some(("s3", Written)), None)),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn a_pending_commit_is_settled_only_while_it_is_the_last_one_started() {
        let records = Memory::default();
        assert_eq!(
            records.promote_pending(1, "index/a", "s1").await.unwrap(),
            None
        );
        assert_eq!(
            records.clear_pending(1, "index/a", "s1").await.unwrap(),
            None
        );
        records.record_pending(7, 1, "index/a", "s1").await.unwrap();
        records.record_pending(7, 1, "index/a", "s2").await.unwrap();
        // The first commit was replaced by the second: settling it changes nothing.
        let started = Some(head(None, Some("s2")));
        assert_eq!(
            records.promote_pending(1, "index/a", "s1").await.unwrap(),
            started
        );
        assert_eq!(
            records.clear_pending(1, "index/a", "s1").await.unwrap(),
            started
        );
        let promoted = Some(head(Some(("s2", IndexBlobSource::Written)), None));
        for _ in 0..2 {
            assert_eq!(
                records.promote_pending(1, "index/a", "s2").await.unwrap(),
                promoted
            );
        }
        // A commit GitHub refused is dropped, and the last commit stays.
        records.record_pending(7, 1, "index/a", "s3").await.unwrap();
        for _ in 0..2 {
            assert_eq!(
                records.clear_pending(1, "index/a", "s3").await.unwrap(),
                promoted
            );
        }
    }

    #[tokio::test]
    async fn history_judges_only_where_nothing_was_committed_or_vouched_for() {
        use IndexBlobSource::{History, Refused, Written};
        // (the row before, the verdict recorded, the row after)
        for (before, judged, after) in [
            (None, Refused, head(Some(("s2", Refused)), None)),
            (None, History, head(Some(("s2", History)), None)),
            (
                Some(head(Some(("s1", Refused)), Some("p"))),
                History,
                head(Some(("s2", History)), Some("p")),
            ),
            (
                Some(head(None, Some("p"))),
                Refused,
                head(Some(("s2", Refused)), Some("p")),
            ),
            (
                Some(head(Some(("s1", History)), None)),
                Refused,
                head(Some(("s1", History)), None),
            ),
            (
                Some(head(Some(("s1", Written)), Some("p"))),
                History,
                head(Some(("s1", Written)), Some("p")),
            ),
        ] {
            let records = Memory::default();
            if let Some(before) = &before {
                let key = index_head_fingerprint(1, "index/a");
                records
                    .index_heads
                    .lock()
                    .await
                    .insert(key, (7, before.clone()));
            }
            assert_eq!(
                records
                    .record_judged(7, 1, "index/a", "s2", judged)
                    .await
                    .unwrap(),
                Some(after.clone()),
                "{before:?} then {judged:?}"
            );
            assert_eq!(records.index_head(1, "index/a").await.unwrap(), Some(after));
        }
    }

    #[tokio::test]
    async fn an_index_row_is_keyed_by_repository_and_path() {
        let records = Memory::default();
        records
            .record_committed(7, 1, "index/a", "s1")
            .await
            .unwrap();
        for (repo, path, found) in [
            (1, "index/a", true),
            (2, "index/a", false),
            (1, "index/b", false),
        ] {
            assert_eq!(
                records.index_head(repo, path).await.unwrap().is_some(),
                found,
                "{repo} {path}"
            );
            assert_eq!(
                records
                    .promote_pending(repo, path, "s1")
                    .await
                    .unwrap()
                    .is_some(),
                found,
                "{repo} {path}"
            );
        }
    }

    #[tokio::test]
    async fn storage_repository_follows_a_rename_and_keeps_its_id() {
        let records = Memory::default();
        assert_eq!(records.storage_repository(1).await.unwrap(), None);
        let stored = |repo_id, name: &str| StoredRepo {
            repo_id,
            full_name: name.to_owned(),
        };
        // (repository recorded, the row after)
        for ((repo_id, name), after) in [
            ((10, "a/x"), stored(10, "a/x")),
            ((10, "a/y"), stored(10, "a/y")),
            ((11, "a/z"), stored(10, "a/y")),
        ] {
            records
                .record_storage_repository(1, repo_id, name)
                .await
                .unwrap();
            assert_eq!(
                records.storage_repository(1).await.unwrap(),
                Some(after.clone()),
                "{repo_id} {name}"
            );
            assert_eq!(
                records.storage_repositories().await.unwrap(),
                HashMap::from([(1, after)])
            );
        }
    }

    #[tokio::test]
    async fn a_freed_organisations_index_and_storage_rows_go_with_it() {
        let records = Memory::default();
        // (organisation, storage repository)
        for (org_id, repo_id) in [(1, 10), (2, 20)] {
            records
                .record_committed(org_id, repo_id, "index/a", "s1")
                .await
                .unwrap();
            records
                .record_storage_repository(org_id, repo_id, "a/x")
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
        assert_eq!(records.index_head(10, "index/a").await.unwrap(), None);
        assert_eq!(
            records.index_head(20, "index/a").await.unwrap(),
            Some(head(Some(("s1", IndexBlobSource::Written)), None))
        );
        let kept: Vec<u64> = records
            .storage_repositories()
            .await
            .unwrap()
            .into_keys()
            .collect();
        assert_eq!(kept, [2]);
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
            .set_slug_holders(&[hold("acme", 1), hold("acme-2", 1), hold("globex", 2)])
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
        assert_eq!(found["acme-2"].left_at, Some(left));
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

        // Every name of a freed holder is another organisation's to take.
        records
            .set_slug_holders(&[hold("acme", 3), hold("acme-2", 3)])
            .await
            .unwrap();
        assert_eq!(
            held(&records).await,
            holders(&[("acme", 3), ("acme-2", 3), ("globex", 2)])
        );
    }

    #[tokio::test]
    async fn slug_holders_are_added_kept_and_never_shared() {
        let records = Memory::default();
        assert_eq!(held(&records).await, holders(&[]));

        records
            .set_slug_holders(&[hold("acme", 1), hold("globex", 2)])
            .await
            .unwrap();
        assert_eq!(held(&records).await, holders(&[("acme", 1), ("globex", 2)]));

        // An organisation's new slug is added beside the one it holds.
        records
            .set_slug_holders(&[hold("acme-2", 1)])
            .await
            .unwrap();
        let kept = holders(&[("acme", 1), ("acme-2", 1), ("globex", 2)]);
        assert_eq!(held(&records).await, kept);

        // A slug already held is refused, also one its holder no longer names, and the changes before it in the batch
        // are not kept.
        for batch in [
            vec![hold("acme", 3)],
            vec![hold("initech", 4), hold("globex", 1)],
        ] {
            let refused = records.set_slug_holders(&batch).await;
            assert!(
                matches!(refused, Err(RecordsError::SlugHeld)),
                "{batch:?}: {refused:?}"
            );
            assert_eq!(held(&records).await, kept, "{batch:?}");
        }
    }
}
