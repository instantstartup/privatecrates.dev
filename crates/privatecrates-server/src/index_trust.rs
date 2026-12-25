//! Which index files the registry serves (SPEC §10.3): one whose current blob the server wrote, or, for a blob from
//! before the server recorded its writes, one its storage App's verified commit wrote. Any other blob is refused until
//! an administrator restores the file, and is reported once.

use std::sync::Arc;

use privatecrates_common::{index::IndexFile, name::CrateName};

use crate::{
    AppState,
    error::ApiError,
    git_blob::git_blob_sha,
    records::IndexBlobSource,
    tenant::{Tenant, index_path},
};

/// How many verdicts are kept in memory: one per index blob served lately, a few hundred bytes each. A verdict that
/// falls out is read again from the records, never judged again.
const TRUST_CAPACITY: u64 = 200_000;

/// Verdicts by storage repository ID, index path and blob sha. A blob sha names its content, so a verdict never goes
/// stale.
pub(crate) type TrustCache = moka::future::Cache<(u64, String, String), Trust>;

pub(crate) fn trust_cache() -> TrustCache {
    moka::future::Cache::builder()
        .max_capacity(TRUST_CAPACITY)
        .build()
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

/// Whether the blob `sha` at the index path `path` may be served. A blob judged before answers from memory or the
/// records; one never judged is judged by its history, once, and concurrent first asks share that. A failure to
/// judge is the error, with nothing recorded, so the next ask judges again.
pub(crate) async fn trusted(
    state: &AppState,
    tenant: &Tenant,
    path: &str,
    sha: &str,
) -> Result<Trust, ApiError> {
    let key = (tenant.storage_repo_id, path.to_owned(), sha.to_owned());
    state
        .index_trust
        .try_get_with(key, async {
            let records = state.terms.records();
            let repo_id = tenant.storage_repo_id;
            if let Some(source) = records.index_blob(repo_id, path, sha).await? {
                return Ok(source.into());
            }
            let source = judge_by_history(state, tenant, path, sha).await?;
            records
                .record_index_blob(repo_id, path, sha, source)
                .await?;
            Ok::<_, ApiError>(source.into())
        })
        .await
        .map_err(Arc::unwrap_or_clone)
}

/// `name`'s index file, for a publish or yank to build on: refused with [`ApiError::IndexNotTrusted`] when it may not
/// be served, so that every blob the server writes derives from a trusted one, or from none.
pub(crate) async fn trusted_index(
    state: &AppState,
    tenant: &Tenant,
    name: &CrateName,
) -> Result<Option<(String, IndexFile)>, ApiError> {
    let Some((sha, file)) = current_index(state, tenant, name).await? else {
        return Ok(None);
    };
    match trusted(state, tenant, &index_path(name.as_str()), &sha).await? {
        Trust::Trusted => Ok(Some((sha, file))),
        Trust::Refused => Err(ApiError::IndexNotTrusted {
            name: name.to_string(),
        }),
    }
}

/// Records `content` as written at the index path `path`, before the server commits it, so that it is served once
/// committed. A crash between the two leaves a verdict for a blob that does not exist, which only that exact content
/// could ever match.
pub(crate) async fn record_written(
    state: &AppState,
    tenant: &Tenant,
    path: &str,
    content: &[u8],
) -> Result<(), ApiError> {
    let sha = git_blob_sha(content);
    let repo_id = tenant.storage_repo_id;
    state
        .terms
        .records()
        .record_index_blob(repo_id, path, &sha, IndexBlobSource::Written)
        .await?;
    state
        .index_trust
        .insert((repo_id, path.to_owned(), sha), Trust::Trusted)
        .await;
    Ok(())
}

/// Whether `version` is a line of `name`'s index file, and that file may be served: what a download needs.
pub(crate) async fn lists_version(
    state: &AppState,
    tenant: &Tenant,
    name: &CrateName,
    version: &str,
) -> Result<bool, ApiError> {
    let Some((sha, file)) = current_index(state, tenant, name).await? else {
        return Ok(false);
    };
    let trust = trusted(state, tenant, &index_path(name.as_str()), &sha).await?;
    Ok(trust == Trust::Trusted && file.contains_version(version))
}

/// `name`'s index file as the storage repository holds it now, with its blob sha.
async fn current_index(
    state: &AppState,
    tenant: &Tenant,
    name: &CrateName,
) -> Result<Option<(String, IndexFile)>, ApiError> {
    let Some((sha, content)) = tenant
        .file(&state.gh, &state.blobs, &index_path(name.as_str()))
        .await?
    else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&content)
        .map_err(|_| ApiError::internal("an index file is not UTF-8"))?;
    let file =
        IndexFile::parse(text).map_err(|_| ApiError::internal("an index file is corrupt"))?;
    Ok(Some((sha, file)))
}

/// A blob the server has no verdict on: vouched for only when the newest commit that changed its path is our storage
/// App's, and left exactly this blob there. The second check matters because a file's history can leave out a merge
/// that changed it.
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
