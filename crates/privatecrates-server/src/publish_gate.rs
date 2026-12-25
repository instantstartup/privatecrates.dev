//! What a publish passes before its body is read: who sends it, from the headers alone, and the publish limit. Only
//! then is the body read, up to its cap.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use axum::{
    body::Body,
    http::{HeaderMap, header},
};
use bytes::Bytes;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use sha2::{Digest, Sha256};

use crate::{
    AppState,
    auth::{Caller, Credential},
    config::Config,
    error::ApiError,
    oidc::VerifiedToken,
    routes::resolver,
    tenant::Tenant,
};

/// A publish's body beyond the `.crate` itself: the metadata JSON and the framing.
const PUBLISH_OVERHEAD: u64 = 1024 * 1024;

/// The largest publish body, and so the largest body the server accepts on any route.
pub(crate) fn body_limit(config: &Config) -> u64 {
    u64::try_from(config.max_crate_bytes).unwrap_or(u64::MAX) + PUBLISH_OVERHEAD
}

/// A publish's credential, checked as far as the headers allow.
pub enum Identified {
    /// An Actions OIDC token from a repository in this organisation. Its audience, which binds it to the crate's
    /// name, version and checksum, is checked once the body is read.
    Workflow {
        token: String,
        verified: Box<VerifiedToken>,
        repository_id: u64,
    },
    /// A person who may use this registry.
    User { caller: Caller },
}

/// Who sends a publish, from its credential alone, or why they may not publish here at all.
pub async fn identify(
    state: &AppState,
    tenant: &Tenant,
    credential: Credential,
) -> Result<Identified, ApiError> {
    match credential {
        Credential::Oidc(token) => {
            let verified = state.oidc.validate_identity(&token).await?;
            if verified.claims.owner_id() != Some(tenant.org_id) {
                return Err(ApiError::WorkflowOutsideOrganisation);
            }
            let repository_id = verified
                .claims
                .repository_id()
                .ok_or(ApiError::OidcRepositoryMissing)?;
            Ok(Identified::Workflow {
                token,
                verified: Box::new(verified),
                repository_id,
            })
        }
        Credential::Registry(_) => Err(ApiError::RegistryTokenReadOnly),
        credential @ (Credential::AppUser(_) | Credential::GitHub(_)) => {
            let resolver = resolver(state, tenant);
            let caller = resolver.caller(credential).await?;
            // Before anything about this registry's settings or organisation: an outsider learns nothing more.
            if !resolver.can_use_registry(&caller).await? {
                return Err(ApiError::NoAccess);
            }
            Ok(Identified::User { caller })
        }
    }
}

/// Reads a publish's body, refusing it once it passes `limit` bytes.
pub async fn read_body(body: Body, limit: u64) -> Result<Bytes, ApiError> {
    let cap = usize::try_from(limit).unwrap_or(usize::MAX);
    match Limited::new(body, cap).collect().await {
        Ok(collected) => Ok(collected.to_bytes()),
        Err(e) if e.is::<LengthLimitError>() => Err(ApiError::BodyTooLarge { limit }),
        // The client stopped sending: what arrived is not a whole publish.
        Err(_) => Err(ApiError::BodyTruncated),
    }
}

/// A fixed-window limit on publishes per token (SPEC §10.2).
pub struct PublishLimiter {
    per_minute: u32,
    counts: moka::future::Cache<[u8; 32], Arc<AtomicU32>>,
}

impl PublishLimiter {
    pub(crate) fn new(per_minute: u32) -> Self {
        Self {
            per_minute,
            counts: moka::future::Cache::builder()
                .max_capacity(100_000)
                .time_to_live(Duration::from_secs(60))
                .build(),
        }
    }

    pub async fn allow(&self, headers: &HeaderMap) -> bool {
        let key: [u8; 32] = Sha256::digest(
            headers
                .get(header::AUTHORIZATION)
                .map(|v| v.as_bytes())
                .unwrap_or_default(),
        )
        .into();
        let count = self
            .counts
            .get_with(key, async { Arc::new(AtomicU32::new(0)) })
            .await;
        count.fetch_add(1, Ordering::Relaxed) < self.per_minute
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_body_past_its_limit_is_refused() {
        let read = read_body(Body::from(vec![0u8; 10]), 10).await.unwrap();
        assert_eq!(read.len(), 10);
        let refused = read_body(Body::from(vec![0u8; 11]), 10).await;
        assert!(
            matches!(refused, Err(ApiError::BodyTooLarge { limit: 10 })),
            "{refused:?}"
        );
    }
}
