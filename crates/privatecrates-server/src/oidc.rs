//! GitHub Actions OIDC tokens (SPEC §6.4), and the read-only registry tokens we exchange them for.

use std::{
    sync::RwLock,
    time::{Duration, Instant},
};

use apollo_errors::Error;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, jwk::JwkSet};
use miette::Diagnostic;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::github::now_secs;

/// The claims we use from an Actions OIDC token. GitHub sends IDs as strings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionsClaims {
    pub repository: String,
    pub repository_id: String,
    pub repository_owner_id: String,
    /// `owner/repo/.github/workflows/release.yml@refs/tags/v1`
    pub job_workflow_ref: String,
    #[serde(default)]
    pub environment: Option<String>,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub sha: Option<String>,
    /// The login of the account that started the run: who pushed, published the release or ran the workflow.
    pub actor: String,
    pub actor_id: String,
    /// What triggered the run, e.g. `push` (see [`privatecrates_common::trigger`]).
    pub event_name: String,
    /// The git ref the run is for, e.g. `refs/tags/v1`.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// `branch` or `tag`.
    #[serde(default)]
    pub ref_type: Option<String>,
    #[serde(default)]
    pub run_attempt: Option<String>,
}

impl ActionsClaims {
    pub fn repository_id(&self) -> Option<u64> {
        self.repository_id.parse().ok()
    }

    pub fn actor_id(&self) -> Option<u64> {
        self.actor_id.parse().ok()
    }

    pub fn owner_id(&self) -> Option<u64> {
        self.repository_owner_id.parse().ok()
    }

    /// The workflow file name, e.g. `release.yml`, if the workflow is in the token's own repository. A reusable
    /// workflow from another repository does not count as the repository's own publishing workflow.
    pub fn own_workflow_file(&self) -> Option<&str> {
        let (path, _ref) = self.job_workflow_ref.split_once('@')?;
        let rest = path.strip_prefix(&self.repository)?;
        rest.strip_prefix("/.github/workflows/")
            .filter(|f| !f.is_empty() && !f.contains('/'))
    }
}

/// An Actions OIDC token whose signature, issuer and expiry are valid, from [`Oidc::validate_identity`]. Its claims
/// say who it is from; that it is for this request is still to be checked, by [`Self::for_audience`], which alone
/// gives the claims.
#[derive(Debug, Deserialize)]
pub struct VerifiedToken {
    #[serde(flatten)]
    claims: ActionsClaims,
    aud: Audience,
}

/// A JWT's `aud`: one audience, or several.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

impl VerifiedToken {
    /// The ID of the account that owns the workflow's repository.
    pub fn owner_id(&self) -> Option<u64> {
        self.claims.owner_id()
    }

    /// The ID of the workflow's repository.
    pub fn repository_id(&self) -> Option<u64> {
        self.claims.repository_id()
    }

    /// The claims, if the token was issued for exactly `audience`.
    pub fn for_audience(self, audience: &str) -> Result<ActionsClaims, OidcError> {
        let matches = match &self.aud {
            Audience::One(aud) => aud == audience,
            Audience::Many(auds) => auds.iter().any(|aud| aud == audience),
        };
        if !matches {
            return Err(OidcError::invalid("InvalidAudience"));
        }
        Ok(self.claims)
    }
}

#[derive(Debug, Error, Diagnostic)]
pub enum OidcError {
    #[error("{reason}")]
    #[diagnostic(code(oidc::invalid))]
    Invalid { reason: String },
    #[error("could not fetch GitHub's OIDC signing keys")]
    #[diagnostic(code(oidc::keys_unavailable))]
    Keys {
        #[source]
        source: crate::http_error::HttpError,
    },
}

impl OidcError {
    fn invalid(reason: impl Into<String>) -> Self {
        Self::Invalid {
            reason: reason.into(),
        }
    }

    fn keys(e: reqwest::Error) -> Self {
        Self::Keys { source: e.into() }
    }
}

pub struct Oidc {
    http: reqwest::Client,
    issuer: String,
    jwks_url: Url,
    keys: RwLock<Option<(JwkSet, Instant)>>,
}

const KEYS_TTL: Duration = Duration::from_secs(60 * 60);
/// A token signed by a key we have not seen may mean GitHub rotated keys; refetch, but not more often than this.
const MIN_REFETCH: Duration = Duration::from_secs(60);

impl Oidc {
    pub fn new(issuer: String, jwks_url: Url) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .expect("a basic HTTP client builds"),
            issuer,
            jwks_url,
            keys: RwLock::new(None),
        }
    }

    /// Validates an Actions OIDC token's signature, issuer, expiry and exact audience.
    pub async fn validate(&self, token: &str, audience: &str) -> Result<ActionsClaims, OidcError> {
        self.validate_identity(token).await?.for_audience(audience)
    }

    /// Validates an Actions OIDC token's signature, issuer and expiry: who it is from, before what it is for is
    /// known. Its audience is checked with [`VerifiedToken::for_audience`].
    pub async fn validate_identity(&self, token: &str) -> Result<VerifiedToken, OidcError> {
        let header =
            jsonwebtoken::decode_header(token).map_err(|e| OidcError::invalid(e.to_string()))?;
        let kid = header.kid.ok_or_else(|| OidcError::invalid("no key ID"))?;
        let jwk = match self.key(&kid, false).await? {
            Some(jwk) => jwk,
            None => self
                .key(&kid, true)
                .await?
                .ok_or_else(|| OidcError::invalid("unknown signing key"))?,
        };
        let key = DecodingKey::from_jwk(&jwk).map_err(|e| OidcError::invalid(e.to_string()))?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[&self.issuer]);
        validation.validate_aud = false;
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        jsonwebtoken::decode::<VerifiedToken>(token, &key, &validation)
            .map(|data| data.claims)
            .map_err(|e| OidcError::invalid(e.to_string()))
    }

    async fn key(
        &self,
        kid: &str,
        force: bool,
    ) -> Result<Option<jsonwebtoken::jwk::Jwk>, OidcError> {
        let fresh = {
            let keys = self.keys.read().expect("keys lock");
            match &*keys {
                Some((set, fetched)) => {
                    let age = fetched.elapsed();
                    let usable = age < KEYS_TTL && !(force && age >= MIN_REFETCH);
                    usable.then(|| set.find(kid).cloned())
                }
                None => None,
            }
        };
        if let Some(found) = fresh {
            return Ok(found);
        }
        Ok(self.fetch().await?.find(kid).cloned())
    }

    /// GitHub's signing keys, for checking provenance long after its tokens expired.
    pub async fn key_set(&self) -> Result<JwkSet, OidcError> {
        let cached = self
            .keys
            .read()
            .expect("keys lock")
            .as_ref()
            .filter(|(_, fetched)| fetched.elapsed() < KEYS_TTL)
            .map(|(set, _)| set.clone());
        match cached {
            Some(set) => Ok(set),
            None => self.fetch().await,
        }
    }

    async fn fetch(&self) -> Result<JwkSet, OidcError> {
        let set: JwkSet = self
            .http
            .get(self.jwks_url.clone())
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(OidcError::keys)?
            .json()
            .await
            .map_err(OidcError::keys)?;
        *self.keys.write().expect("keys lock") = Some((set.clone(), Instant::now()));
        Ok(set)
    }
}

/// Read-only registry tokens (`pcr_…`): signed by us, verified without storage, valid for one hour.
pub struct RegistryTokens {
    encoding: EncodingKey,
    decoding: DecodingKey,
    issuer: String,
}

pub const REGISTRY_TOKEN_PREFIX: &str = "pcr_";
const REGISTRY_TOKEN_TTL: u64 = 60 * 60;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RegistryClaims {
    /// The URL of the server that issued the token; only that server accepts it.
    iss: String,
    /// The tenant slug.
    aud: String,
    /// The GitHub repository ID the token was issued to.
    sub: String,
    pub org_id: u64,
    pub scope: String,
    iat: u64,
    pub exp: u64,
    /// The login and user ID of the account that started the workflow run. Absent from tokens issued before tokens
    /// carried it.
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    actor_id: Option<u64>,
}

impl RegistryClaims {
    pub fn repository_id(&self) -> Option<u64> {
        self.sub.parse().ok()
    }

    /// The run's actor, login and user ID: `None` when the token names none.
    pub fn actor(&self) -> Option<(&str, u64)> {
        Some((self.actor.as_deref()?, self.actor_id?))
    }
}

impl RegistryTokens {
    /// Tokens signed with `secret`, naming `issuer`, this server's URL, as the server that issued them.
    pub fn new(secret: &[u8], issuer: String) -> Result<Self, jsonwebtoken::errors::Error> {
        Ok(Self {
            encoding: EncodingKey::from_secret(secret)?,
            decoding: DecodingKey::from_secret(secret)?,
            issuer,
        })
    }

    /// A token for a workflow run in `repository_id`, started by `actor` (login and user ID).
    pub fn issue(
        &self,
        slug: &str,
        org_id: u64,
        repository_id: u64,
        (actor, actor_id): (&str, u64),
    ) -> (String, u64) {
        let now = now_secs();
        let exp = now + REGISTRY_TOKEN_TTL;
        let claims = RegistryClaims {
            iss: self.issuer.clone(),
            aud: slug.into(),
            sub: repository_id.to_string(),
            org_id,
            scope: "read".into(),
            iat: now,
            exp,
            actor: Some(actor.into()),
            actor_id: Some(actor_id),
        };
        let jwt = jsonwebtoken::encode(&Header::new(Algorithm::HS256), &claims, &self.encoding)
            .expect("HS256 signing cannot fail");
        (format!("{REGISTRY_TOKEN_PREFIX}{jwt}"), exp)
    }

    /// Verifies a registry token for this tenant.
    pub fn verify(&self, token: &str, slug: &str) -> Option<RegistryClaims> {
        let jwt = token.strip_prefix(REGISTRY_TOKEN_PREFIX)?;
        let mut validation = Validation::new(Algorithm::HS256);
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[slug]);
        validation.leeway = 0;
        jsonwebtoken::decode::<RegistryClaims>(jwt, &self.decoding, &validation)
            .ok()
            .map(|d| d.claims)
            .filter(|c| c.scope == "read")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims(repository: &str, workflow_ref: &str) -> ActionsClaims {
        ActionsClaims {
            repository: repository.into(),
            repository_id: "5".into(),
            repository_owner_id: "100".into(),
            job_workflow_ref: workflow_ref.into(),
            environment: None,
            run_id: None,
            sha: None,
            actor: "alice".into(),
            actor_id: "7".into(),
            event_name: "push".into(),
            git_ref: "refs/tags/v1".into(),
            ref_type: Some("tag".into()),
            run_attempt: Some("1".into()),
        }
    }

    #[test]
    fn workflow_file_must_be_in_the_same_repository() {
        let c = claims(
            "acme/story-engine",
            "acme/story-engine/.github/workflows/release.yml@refs/tags/v1",
        );
        assert_eq!(c.own_workflow_file(), Some("release.yml"));
        let reusable = claims(
            "acme/story-engine",
            "acme/shared/.github/workflows/release.yml@refs/heads/main",
        );
        assert_eq!(reusable.own_workflow_file(), None);
        let prefix_trick = claims(
            "acme/story",
            "acme/story-engine/.github/workflows/release.yml@refs/heads/main",
        );
        assert_eq!(prefix_trick.own_workflow_file(), None);
    }

    /// An Actions token for `audience`, and an [`Oidc`] that trusts its signer.
    async fn signed(audience: &str) -> (privatecrates_testkit::FakeGitHub, Oidc, String) {
        let fake = privatecrates_testkit::FakeGitHub::start().await;
        let org = fake.add_org("acme", "acme");
        let claims = fake.actions_claims(&org, "acme/story-engine", 5, "release.yml");
        let token = fake.oidc_token(audience, &claims);
        let oidc = Oidc::new(fake.oidc_issuer(), fake.oidc_jwks_url().parse().unwrap());
        (fake, oidc, token)
    }

    #[tokio::test]
    async fn identity_is_checked_apart_from_the_audience() {
        let (_fake, oidc, token) = signed("https://acme.example/publish").await;
        let verified = oidc.validate_identity(&token).await.unwrap();
        assert_eq!(verified.repository_id(), Some(5));
        assert!(verified.for_audience("https://elsewhere.example").is_err());
        let verified = oidc.validate_identity(&token).await.unwrap();
        assert!(
            verified
                .for_audience("https://acme.example/publish")
                .is_ok()
        );
        assert!(oidc.validate_identity("eyJ.not.signed").await.is_err());
    }

    #[tokio::test]
    async fn validate_still_needs_the_exact_audience() {
        let (_fake, oidc, token) = signed("https://acme.example/publish").await;
        assert!(
            oidc.validate(&token, "https://acme.example/publish")
                .await
                .is_ok()
        );
        let refused = oidc.validate(&token, "https://acme.example/read").await;
        assert!(
            matches!(refused, Err(OidcError::Invalid { .. })),
            "{refused:?}"
        );
    }

    #[test]
    fn registry_tokens_are_bound_to_their_tenant() {
        let tokens = RegistryTokens::new(&[1; 32], "https://privatecrates.dev".into()).unwrap();
        let (token, _) = tokens.issue("acme", 100, 5, ("alice", 7));
        assert!(token.starts_with("pcr_"));
        let claims = tokens.verify(&token, "acme").unwrap();
        assert_eq!(claims.repository_id(), Some(5));
        assert_eq!(claims.org_id, 100);
        assert_eq!(claims.actor(), Some(("alice", 7)));
        assert!(tokens.verify(&token, "other").is_none());
        assert!(
            RegistryTokens::new(&[2; 32], "https://privatecrates.dev".into())
                .unwrap()
                .verify(&token, "acme")
                .is_none()
        );
        assert!(tokens.verify(&token[4..], "acme").is_none());
    }

    #[test]
    fn a_registry_token_from_another_server_is_refused() {
        let ours = RegistryTokens::new(&[1; 32], "https://privatecrates.dev".into()).unwrap();
        let theirs = RegistryTokens::new(&[1; 32], "https://dev.privatecrates.dev".into()).unwrap();
        let (token, _) = ours.issue("acme", 100, 5, ("alice", 7));
        assert!(ours.verify(&token, "acme").is_some());
        assert!(theirs.verify(&token, "acme").is_none());
    }

    #[test]
    fn a_registry_token_without_an_actor_verifies_and_names_none() {
        let tokens = RegistryTokens::new(&[1; 32], "https://privatecrates.dev".into()).unwrap();
        let now = now_secs();
        let claims = serde_json::json!({
            "iss": "https://privatecrates.dev",
            "aud": "acme",
            "sub": "5",
            "org_id": 100,
            "scope": "read",
            "iat": now,
            "exp": now + REGISTRY_TOKEN_TTL,
        });
        let jwt = jsonwebtoken::encode(&Header::new(Algorithm::HS256), &claims, &tokens.encoding)
            .unwrap();
        let claims = tokens
            .verify(&format!("{REGISTRY_TOKEN_PREFIX}{jwt}"), "acme")
            .unwrap();
        assert_eq!(claims.repository_id(), Some(5));
        assert_eq!(claims.actor(), None);
    }
}
