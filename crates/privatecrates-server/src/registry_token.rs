//! Read-only registry tokens (`pcr_…`), which an Actions OIDC token is exchanged for (SPEC §6.4).

use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};

use crate::github::now_secs;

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
