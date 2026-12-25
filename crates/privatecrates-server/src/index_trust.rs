//! Which index files the registry serves (SPEC §10.3): one whose current blob is the last the server committed there,
//! or, at a path the server has not committed to since it began recording its writes, one its storage App's verified
//! commit wrote. Any other blob, an earlier one the server wrote included, is refused until an administrator restores
//! the file, and is reported once.

use std::{collections::HashSet, sync::Arc};

use privatecrates_common::{
    index::{IndexFile, version_key},
    name::CrateName,
};

use moka::{Entry, ops::compute::Op};

use crate::{
    AppState,
    error::ApiError,
    git_blob::git_blob_sha,
    records::{IndexBlobSource, IndexHead, Records, RecordsError},
    tenant::{Tenant, index_path},
};

/// How many index files' rows are kept in memory: one per index file served lately, a few hundred bytes each. A row
/// that falls out is read again from the records, never judged again.
const TRUST_CAPACITY: u64 = 200_000;

/// How many refused blobs are remembered as reported, so each is logged once; a few dozen bytes each.
const REPORTED_CAPACITY: u64 = 10_000;

/// How many versions the version sets kept in memory hold together, a few dozen bytes each.
const VERSIONS_CAPACITY: u64 = 500_000;

pub(crate) struct IndexTrust {
    /// The records' row for each index file, by storage repository ID and index path, `None` where there is none.
    /// Only [`IndexTrust::put_head`] changes an entry; with one server running, nothing else changes a row.
    heads: moka::future::Cache<(u64, String), Option<IndexHead>>,
    /// The refused blobs already reported, by storage repository ID, index path and blob sha.
    reported: moka::future::Cache<(u64, String, String), ()>,
    /// The versions an index blob lists, by storage repository ID and blob sha, each as [`version_key`] gives it: a
    /// download looks its version up here rather than parsing the file again.
    versions: moka::future::Cache<(u64, String), Arc<HashSet<String>>>,
}

impl Default for IndexTrust {
    fn default() -> Self {
        Self {
            heads: moka::future::Cache::builder()
                .max_capacity(TRUST_CAPACITY)
                .build(),
            reported: moka::future::Cache::builder()
                .max_capacity(REPORTED_CAPACITY)
                .build(),
            versions: moka::future::Cache::builder()
                .weigher(|_, versions: &Arc<HashSet<String>>| {
                    u32::try_from(versions.len())
                        .unwrap_or(u32::MAX)
                        .saturating_add(1)
                })
                .max_capacity(VERSIONS_CAPACITY)
                .build(),
        }
    }
}

impl IndexTrust {
    /// Puts the row that `records` answers in place of the path's entry, and answers it. moka runs one computation of
    /// an entry at a time, and every records call that fills or changes an entry runs inside one, so a read never
    /// puts back a row older than one a write put there.
    async fn put_head(
        &self,
        key: (u64, String),
        records: impl Future<Output = Result<Option<IndexHead>, RecordsError>>,
    ) -> Result<Option<IndexHead>, ApiError> {
        let computed = self
            .heads
            .entry(key)
            .and_try_compute_with(|_| async move { records.await.map(Op::Put) })
            .await?;
        Ok(computed.into_entry().and_then(Entry::into_value))
    }

    /// Whether the blob `sha` at the index path `path` of storage repository `repo_id` may be served, as
    /// [`trusted`] says; `judge` asks the path's history, and runs only for a blob never judged.
    async fn decide(
        &self,
        records: &dyn Records,
        org_id: u64,
        repo_id: u64,
        path: &str,
        sha: &str,
        judge: impl Future<Output = Result<IndexBlobSource, ApiError>>,
    ) -> Result<Trust, ApiError> {
        let key = (repo_id, path.to_owned());
        let cached = self
            .heads
            .get(&key)
            .await
            .map(|head| verdict(head.as_ref(), sha));
        let decided = match cached {
            Some(decided @ (Verdict::Serve | Verdict::Promote)) => decided,
            // Not in memory, or it would refuse: the records may hold a later row.
            _ => {
                let head = self
                    .put_head(key.clone(), records.index_head(repo_id, path))
                    .await?;
                verdict(head.as_ref(), sha)
            }
        };
        // The row the records answer decides: one in memory may hold a commit they have since dropped.
        let settled = match decided {
            Verdict::Serve => return Ok(Trust::Trusted),
            Verdict::Refuse => None,
            Verdict::Promote => {
                self.put_head(key, records.promote_pending(repo_id, path, sha))
                    .await?
            }
            Verdict::Judge => {
                let source = judge.await?;
                let head = self
                    .put_head(
                        key,
                        records.record_judged(org_id, repo_id, path, sha, source),
                    )
                    .await?;
                if source == IndexBlobSource::Refused {
                    // `judge_by_history` reported it.
                    self.reported
                        .insert((repo_id, path.to_owned(), sha.to_owned()), ())
                        .await;
                }
                head
            }
        };
        if let Some(head) = settled
            && matches!(verdict(Some(&head), sha), Verdict::Serve | Verdict::Promote)
        {
            return Ok(Trust::Trusted);
        }
        let reported = self
            .reported
            .entry((repo_id, path.to_owned(), sha.to_owned()))
            .or_insert(())
            .await;
        if reported.is_fresh() {
            // The path is left out: it names a crate.
            log::warn!(
                org_id = org_id;
                "an index file is not as the registry last wrote it, so it is not served"
            );
        }
        Ok(Trust::Refused)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trust {
    Trusted,
    Refused,
}

impl From<IndexBlobSource> for Trust {
    fn from(source: IndexBlobSource) -> Self {
        match source {
            IndexBlobSource::Written | IndexBlobSource::History => Self::Trusted,
            IndexBlobSource::Refused => Self::Refused,
        }
    }
}

/// What to do with the blob `current` found at an index path, given the path's row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Serve,
    /// The blob of a commit the server started and whose outcome it did not record: serve it, and record it.
    Promote,
    Refuse,
    /// Ask the path's history, as the server has neither committed there nor seen history vouch for a blob there.
    Judge,
}

fn verdict(head: Option<&IndexHead>, current: &str) -> Verdict {
    let Some(head) = head else {
        return Verdict::Judge;
    };
    let at_head = head.blob.as_ref().is_some_and(|blob| blob.sha == current);
    let vouched = head
        .blob
        .as_ref()
        .is_some_and(|blob| blob.source != IndexBlobSource::Refused);
    if at_head && vouched {
        return Verdict::Serve;
    }
    // The server started this commit on a blob it trusted, has started none since, and was not told it failed.
    if head.pending_sha.as_deref() == Some(current) {
        return Verdict::Promote;
    }
    if at_head || vouched {
        // Refused already, or any blob but the last one served there, an earlier one the server committed included.
        Verdict::Refuse
    } else {
        Verdict::Judge
    }
}

/// Whether the blob `sha` at the index path `path` may be served. A row in memory that would refuse it is read again
/// from the records first. A blob at a path never vouched for is judged by its history, once. A failure to judge is
/// the error, with nothing recorded, so the next ask judges again.
pub(crate) async fn trusted(
    state: &AppState,
    tenant: &Tenant,
    path: &str,
    sha: &str,
) -> Result<Trust, ApiError> {
    state
        .index_trust
        .decide(
            state.terms.records(),
            tenant.org_id,
            tenant.storage_repo_id,
            path,
            sha,
            judge_by_history(state, tenant, path, sha),
        )
        .await
}

/// `name`'s index file, for a publish or yank to build on: refused with [`ApiError::IndexNotTrusted`] when it may not
/// be served, so that every blob the server writes derives from a trusted one, or from none.
pub(crate) async fn trusted_index(
    state: &AppState,
    tenant: &Tenant,
    name: &CrateName,
) -> Result<Option<(String, IndexFile)>, ApiError> {
    match current_trust(state, tenant, &index_path(name.as_str())).await? {
        None => Ok(None),
        Some((sha, Trust::Trusted)) => {
            let file = read_index(state, tenant, &sha).await?;
            Ok(Some((sha, file)))
        }
        Some((_, Trust::Refused)) => Err(ApiError::IndexNotTrusted {
            name: name.to_string(),
        }),
    }
}

/// `name`'s index file when it exists and may be served, for a reader that leaves out what is refused.
pub(crate) async fn served_index(
    state: &AppState,
    tenant: &Tenant,
    name: &str,
) -> Result<Option<(String, IndexFile)>, ApiError> {
    match current_trust(state, tenant, &index_path(name)).await? {
        Some((sha, Trust::Trusted)) => {
            let file = read_index(state, tenant, &sha).await?;
            Ok(Some((sha, file)))
        }
        None | Some((_, Trust::Refused)) => Ok(None),
    }
}

/// The blob sha at `path` and whether it may be served; `None` when no file is there.
pub(crate) async fn current_trust(
    state: &AppState,
    tenant: &Tenant,
    path: &str,
) -> Result<Option<(String, Trust)>, ApiError> {
    let Some(sha) = tenant.file_sha(path) else {
        return Ok(None);
    };
    let trust = trusted(state, tenant, path, &sha).await?;
    Ok(Some((sha, trust)))
}

/// Records `content` as the commit the server is about to make at the index path `path`, so that a crash before
/// [`record_committed`] leaves it served once found there, and answers its blob sha. It replaces any commit started
/// there before, which is then served by nothing.
pub(crate) async fn record_pending(
    state: &AppState,
    tenant: &Tenant,
    path: &str,
    content: &[u8],
) -> Result<String, ApiError> {
    let sha = git_blob_sha(content);
    let repo_id = tenant.storage_repo_id;
    let records = state.terms.records();
    let pending = async {
        records
            .record_pending(tenant.org_id, repo_id, path, &sha)
            .await
            .map(Some)
    };
    state
        .index_trust
        .put_head((repo_id, path.to_owned()), pending)
        .await?;
    Ok(sha)
}

/// Drops the commit of the blob `sha` started at the index path `path`, once GitHub's answer shows it was not made,
/// so that nothing serves it.
pub(crate) async fn clear_pending(
    state: &AppState,
    tenant: &Tenant,
    path: &str,
    sha: &str,
) -> Result<(), ApiError> {
    let repo_id = tenant.storage_repo_id;
    let cleared = state.terms.records().clear_pending(repo_id, path, sha);
    state
        .index_trust
        .put_head((repo_id, path.to_owned()), cleared)
        .await?;
    Ok(())
}

/// Records the blob `sha` as the server's commit at the index path `path`, once that commit succeeded: the one blob
/// served there from now on.
pub(crate) async fn record_committed(
    state: &AppState,
    tenant: &Tenant,
    path: &str,
    sha: &str,
) -> Result<(), ApiError> {
    let repo_id = tenant.storage_repo_id;
    let records = state.terms.records();
    let committed = async {
        records
            .record_committed(tenant.org_id, repo_id, path, sha)
            .await
            .map(Some)
    };
    state
        .index_trust
        .put_head((repo_id, path.to_owned()), committed)
        .await?;
    Ok(())
}

/// Whether `version` is a line of `name`'s index file, and that file may be served: what a download needs. Once a
/// blob has been asked about, this is two lookups in memory, whatever the file's length.
pub(crate) async fn lists_version(
    state: &AppState,
    tenant: &Tenant,
    name: &CrateName,
    version: &str,
) -> Result<bool, ApiError> {
    let Some((sha, Trust::Trusted)) =
        current_trust(state, tenant, &index_path(name.as_str())).await?
    else {
        return Ok(false);
    };
    let versions = state
        .index_trust
        .versions
        .try_get_with((tenant.storage_repo_id, sha.clone()), async {
            let file = read_index(state, tenant, &sha).await?;
            Ok::<_, ApiError>(Arc::new(file.versions().map(version_key).collect()))
        })
        .await
        .map_err(Arc::unwrap_or_clone)?;
    Ok(versions.contains(&version_key(version)))
}

/// The index file whose blob is `sha`.
async fn read_index(state: &AppState, tenant: &Tenant, sha: &str) -> Result<IndexFile, ApiError> {
    let content = tenant.blob(&state.gh, &state.blobs, sha).await?;
    let text = std::str::from_utf8(&content)
        .map_err(|_| ApiError::internal("an index file is not UTF-8"))?;
    IndexFile::parse(text).map_err(|_| ApiError::internal("an index file is corrupt"))
}

/// A blob at a path the server has not committed to: vouched for only when the newest commit that changed its path is
/// our storage App's, and left exactly this blob there. The second check matters because a file's history can leave out
/// a merge that changed it.
async fn judge_by_history(
    state: &AppState,
    tenant: &Tenant,
    path: &str,
    sha: &str,
) -> Result<IndexBlobSource, ApiError> {
    let gh = &state.gh;
    let token = tenant.storage_token(gh).await?;
    let repo = &tenant.storage_repo;
    let commit = gh.last_commit(&token, repo, &tenant.branch, path).await?;
    let app = format!("{}[bot]", state.config.storage_app_slug);
    let vouched = match &commit {
        Some(commit) if commit.by_storage_app(&app) => {
            gh.file_sha_at(&token, repo, path, &commit.sha)
                .await?
                .as_deref()
                == Some(sha)
        }
        _ => false,
    };
    if vouched {
        return Ok(IndexBlobSource::History);
    }
    // The path is left out: it names a crate.
    log::warn!(
        org_id = tenant.org_id,
        commit = commit.as_ref().map_or("none", |c| c.sha.as_str());
        "an index file was changed outside the registry, so it is not served"
    );
    Ok(IndexBlobSource::Refused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use IndexBlobSource::{History, Refused, Written};

    fn head(blob: Option<(&str, IndexBlobSource)>, pending: Option<&str>) -> IndexHead {
        IndexHead {
            blob: blob.map(|(sha, source)| crate::records::IndexBlob {
                sha: sha.to_owned(),
                source,
            }),
            pending_sha: pending.map(str::to_owned),
        }
    }

    #[test]
    fn a_blob_is_served_only_as_the_registry_last_wrote_it() {
        // (the path's row, the blob found there, the verdict)
        for (row, current, expected) in [
            (None, "a", Verdict::Judge),
            (Some(head(Some(("a", Written)), None)), "a", Verdict::Serve),
            (
                Some(head(Some(("a", Written)), Some("b"))),
                "b",
                Verdict::Promote,
            ),
            // An earlier blob the server wrote is any other blob.
            (Some(head(Some(("a", Written)), None)), "b", Verdict::Refuse),
        ] {
            assert_eq!(
                verdict(row.as_ref(), current),
                expected,
                "{row:?} {current}"
            );
        }
    }

    #[tokio::test]
    async fn a_pending_commit_the_records_dropped_is_not_served() {
        let records = crate::records::Memory::default();
        records
            .record_committed(7, 1, "index/a", "a")
            .await
            .unwrap();
        let trust = IndexTrust::default();
        // Memory still holds the commit of "b" as started; the records have dropped it.
        trust
            .heads
            .insert(
                (1, "index/a".to_owned()),
                Some(head(Some(("a", Written)), Some("b"))),
            )
            .await;
        let never_judged = async {
            Err::<IndexBlobSource, _>(ApiError::internal("a blob the records know of was judged"))
        };
        assert_eq!(
            trust
                .decide(&records, 7, 1, "index/a", "b", never_judged)
                .await
                .unwrap(),
            Trust::Refused
        );
        assert_eq!(
            records.index_head(1, "index/a").await.unwrap(),
            Some(head(Some(("a", Written)), None))
        );
    }

    #[test]
    fn only_the_last_write_or_the_pending_one_is_ever_served() {
        let blobs = std::iter::once(None).chain(
            ["a", "b"]
                .into_iter()
                .flat_map(|sha| [Written, History, Refused].map(|source| Some((sha, source)))),
        );
        for blob in blobs {
            for pending in [None, Some("a"), Some("b")] {
                let row = head(blob, pending);
                for current in ["a", "b", "c"] {
                    let found = blob.is_some_and(|(sha, _)| sha == current);
                    let vouched = blob.is_some_and(|(_, source)| source != Refused);
                    let pending = pending == Some(current);
                    let got = verdict(Some(&row), current);
                    let served = matches!(got, Verdict::Serve | Verdict::Promote);
                    assert_eq!(served, (found && vouched) || pending, "{row:?} {current}");
                    // A blob the row already serves is not recorded again.
                    assert_eq!(
                        got == Verdict::Promote,
                        pending && !(found && vouched),
                        "{row:?} {current}"
                    );
                    // History is asked once: only for a blob new at a path never vouched for.
                    assert_eq!(
                        got == Verdict::Judge,
                        !vouched && !found && !pending,
                        "{row:?} {current}"
                    );
                }
            }
        }
    }
}
