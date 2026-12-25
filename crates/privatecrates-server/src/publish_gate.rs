//! What a publish passes before its body is read: who sends it, from the headers alone, and the publish limit. Only
//! then is the body read, up to its cap.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use axum::body::Body;
use bytes::Bytes;
use http_body_util::{BodyExt, LengthLimitError, Limited};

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

/// Who is publishing, by the account that answers for it: a person, or a workflow's repository. However its token
/// is spelled or reissued, one publisher has one key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PublisherKey {
    /// A GitHub user, by ID.
    User(u64),
    /// A GitHub Actions workflow, by its repository's ID.
    Workflow { repository_id: u64 },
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
    User { caller: Caller, user_id: u64 },
}

impl Identified {
    pub fn key(&self) -> PublisherKey {
        match self {
            Self::Workflow { repository_id, .. } => PublisherKey::Workflow {
                repository_id: *repository_id,
            },
            Self::User { user_id, .. } => PublisherKey::User(*user_id),
        }
    }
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
            // Only a registry token resolves to no person, and it is read-only.
            let user_id = resolver
                .user_id(&caller)
                .await?
                .ok_or(ApiError::RegistryTokenReadOnly)?;
            Ok(Identified::User { caller, user_id })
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

/// A fixed-window limit on publishes per publisher (SPEC §10.2).
pub struct PublishLimiter {
    per_minute: u32,
    counts: moka::future::Cache<PublisherKey, Arc<AtomicU32>>,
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

    /// Whether `publisher` may publish once more in this minute's window, counting this publish.
    pub async fn allow(&self, publisher: PublisherKey) -> bool {
        let count = self
            .counts
            .get_with(publisher, async { Arc::new(AtomicU32::new(0)) })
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

    #[tokio::test]
    async fn each_publisher_has_one_window() {
        let limiter = PublishLimiter::new(2);
        let alice = PublisherKey::User(1);
        let workflow = PublisherKey::Workflow { repository_id: 1 };
        // The same user, whatever token they send: one window.
        assert!(limiter.allow(alice).await);
        assert!(limiter.allow(alice).await);
        assert!(!limiter.allow(alice).await);
        // A workflow in a repository with the user's ID, and another user: windows of their own.
        assert!(limiter.allow(workflow).await);
        assert!(limiter.allow(PublisherKey::User(2)).await);
        // Every OIDC token from one repository: one window.
        assert!(limiter.allow(workflow).await);
        assert!(!limiter.allow(workflow).await);
    }
}
