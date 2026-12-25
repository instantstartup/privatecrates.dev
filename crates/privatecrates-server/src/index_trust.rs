//! Which index files the registry serves (SPEC §10.3): one whose current blob the server wrote, or, for a blob from
//! before the server recorded its writes, one its storage App's verified commit wrote. Any other blob is refused until
//! an administrator restores the file, and is reported once.

use std::{collections::HashSet, sync::Arc};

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

/// How many versions the version sets kept in memory hold together, a few dozen bytes each.
const VERSIONS_CAPACITY: u64 = 500_000;

pub(crate) struct IndexTrust {
    /// Verdicts by storage repository ID, index path and blob sha. A blob sha names its content, so a verdict never
    /// goes stale.
    verdicts: moka::future::Cache<(u64, String, String), Trust>,
    /// The versions an index blob lists, by storage repository ID and blob sha, each as [`version_key`] gives it: a
    /// download looks its version up here rather than parsing the file again.
    versions: moka::future::Cache<(u64, String), Arc<HashSet<String>>>,
}

impl Default for IndexTrust {
    fn default() -> Self {
        Self {
            verdicts: moka::future::Cache::builder()
                .max_capacity(TRUST_CAPACITY)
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
        .verdicts
        .try_get_with(key, async {
            let records = state.terms.records();
            let repo_id = tenant.storage_repo_id;
            if let Some(source) = records.index_blob(repo_id, path, sha).await? {
                return Ok(source.into());
            }
            let source = judge_by_history(state, tenant, path, sha).await?;
            records
                .record_index_blob(tenant.org_id, repo_id, path, sha, source)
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
        .record_index_blob(tenant.org_id, repo_id, path, &sha, IndexBlobSource::Written)
        .await?;
    state
        .index_trust
        .verdicts
        .insert((repo_id, path.to_owned(), sha), Trust::Trusted)
        .await;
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

/// A version as a set of versions holds it: build metadata left out, as [`IndexFile::contains_version`] leaves it out
/// when it compares.
fn version_key(version: &str) -> String {
    match semver::Version::parse(version) {
        Ok(mut parsed) => {
            parsed.build = semver::BuildMetadata::EMPTY;
            parsed.to_string()
        }
        Err(_) => version.to_owned(),
    }
}

/// The index file whose blob is `sha`.
async fn read_index(state: &AppState, tenant: &Tenant, sha: &str) -> Result<IndexFile, ApiError> {
    let content = tenant.blob(&state.gh, &state.blobs, sha).await?;
    let text = std::str::from_utf8(&content)
        .map_err(|_| ApiError::internal("an index file is not UTF-8"))?;
    IndexFile::parse(text).map_err(|_| ApiError::internal("an index file is corrupt"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_key_leaves_out_build_metadata_alone() {
        let cases = [
            ("1.0.0", "1.0.0"),
            ("1.0.0+build.5", "1.0.0"),
            ("1.0.0-rc.1+build", "1.0.0-rc.1"),
            ("not a version", "not a version"),
        ];
        for (version, key) in cases {
            assert_eq!(version_key(version), key, "{version}");
        }
    }
}
