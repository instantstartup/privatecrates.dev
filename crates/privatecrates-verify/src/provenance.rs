//! Checks a version's provenance: the GitHub Actions OIDC token stored with its release (SPEC §10.3).

use jsonwebtoken::{Algorithm, DecodingKey, Validation, jwk::JwkSet};
use privatecrates_common::{audience, storage::Owner, trigger};
use serde::Deserialize;

pub struct Expected<'a> {
    pub issuer: &'a str,
    pub base_url: &'a str,
    pub name: &'a str,
    pub version: &'a str,
    pub cksum: &'a str,
    /// The crate's owners when the version was appended.
    pub owner: Option<&'a Owner>,
}

#[derive(Deserialize)]
struct Claims {
    repository: String,
    repository_id: String,
    job_workflow_ref: String,
    #[serde(default)]
    environment: Option<String>,
    #[serde(default)]
    event_name: Option<String>,
    #[serde(rename = "ref", default)]
    git_ref: Option<String>,
}

/// Why a provenance does not show what [`Expected`] asks.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProvenanceError {
    #[error(transparent)]
    KeyNotPublished(#[from] KeyNotPublished),
    #[error("{0}")]
    Invalid(String),
}

/// A provenance whose key ID is in no key set the caller gave: it can be neither shown valid nor shown forged.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "it was signed by key {kid}, which GitHub no longer publishes, so it can't be checked any more"
)]
pub struct KeyNotPublished {
    pub kid: String,
}

impl From<String> for ProvenanceError {
    fn from(reason: String) -> Self {
        Self::Invalid(reason)
    }
}

impl From<&str> for ProvenanceError {
    fn from(reason: &str) -> Self {
        Self::Invalid(reason.to_owned())
    }
}

pub fn check(jwt: &[u8], jwks: &JwkSet, expected: &Expected<'_>) -> Result<(), ProvenanceError> {
    let jwt = std::str::from_utf8(jwt).map_err(|_| "not text")?.trim();
    let header = jsonwebtoken::decode_header(jwt).map_err(|e| e.to_string())?;
    let kid = header.kid.ok_or("no key ID")?;
    let Some(jwk) = jwks.find(&kid) else {
        return Err(KeyNotPublished { kid }.into());
    };
    let key = DecodingKey::from_jwk(jwk).map_err(|e| e.to_string())?;
    let audience = audience::publish(
        expected.base_url,
        expected.name,
        expected.version,
        expected.cksum,
    );
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_issuer(&[expected.issuer]);
    validation.set_audience(&[&audience]);
    // Provenance is checked long after the token expired; the signature and audience are what matter.
    validation.validate_exp = false;
    validation.set_required_spec_claims(&["iss", "aud"]);
    let claims = jsonwebtoken::decode::<Claims>(jwt, &key, &validation)
        .map_err(|e| format!("{e} (expected audience {audience})"))?
        .claims;
    let owner = expected
        .owner
        .ok_or("the crate had no owners file when it was published")?;
    if claims.repository_id != owner.repository_id.to_string() {
        return Err(format!(
            "it was published from {} (ID {}), not the owning repository {}",
            claims.repository, claims.repository_id, owner.repository
        )
        .into());
    }
    let workflow = claims
        .job_workflow_ref
        .split_once('@')
        .and_then(|(path, _)| path.strip_prefix(&claims.repository))
        .and_then(|rest| rest.strip_prefix("/.github/workflows/"))
        .ok_or_else(|| {
            format!(
                "its workflow {} is not in its own repository",
                claims.job_workflow_ref
            )
        })?;
    if !owner.allows_workflow(workflow) {
        return Err(format!("its workflow {workflow} was not allowed to publish").into());
    }
    if let Some(env) = &owner.publish_environment
        && claims.environment.as_ref() != Some(env)
    {
        return Err(format!("it was not published from the `{env}` environment").into());
    }
    if !owner.publish_refs.is_empty() {
        let git_ref = claims
            .git_ref
            .as_deref()
            .ok_or("it does not say which ref its workflow ran on")?;
        if !owner.allows_ref(git_ref) {
            return Err(format!(
                "its workflow ran on {git_ref}, which publish_refs does not allow"
            )
            .into());
        }
    }
    // The service also required the run's actor to have Write access to the owning repository, but that cannot be
    // checked here: GitHub's permissions answer for now, not for when the version was published. The event that
    // triggered the run is in the signed token, so that part of the rule is checked.
    match claims.event_name.as_deref() {
        Some(event) if trigger::may_publish(event) => {}
        Some(event) => {
            return Err(format!(
                "its workflow was triggered by `{event}`, which can run for people without Write access; only {} \
                 may publish",
                trigger::PUBLISH_EVENTS.join(", ")
            )
            .into());
        }
        None => return Err("it does not say what triggered its workflow".into()),
    }
    Ok(())
}
