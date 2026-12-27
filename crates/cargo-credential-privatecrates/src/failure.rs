//! Why the credential provider failed, each message saying what happened and then what to do. Each message holds its
//! cause's text, so no failure has a `source()` and Cargo shows each cause once.

use reqwest::StatusCode;

#[derive(Debug, thiserror::Error)]
pub enum Failure {
    #[error(transparent)]
    Auth(#[from] privatecrates_auth::Error),

    #[error(
        "this GitHub Actions job cannot request an OIDC token. Add `permissions: id-token: write` to the job (see \
         {base}/login#ci)"
    )]
    NoIdTokenPermission { base: String },

    #[error(
        "PrivateCrates supports CI on GitHub Actions only; other CI cannot sign in interactively. Build in GitHub \
         Actions, or vendor dependencies there (see {base}/login#ci)"
    )]
    OtherCi { base: String },

    #[error(
        "not signed in to {base}. Run `{login}` in a terminal, then try again: this Cargo run has no terminal to show \
         the GitHub sign-in in (editors run Cargo in the background)"
    )]
    NotSignedIn { base: String, login: String },

    #[error(
        "in GitHub Actions, this credential provider can read and publish; yank from a developer machine with push \
         access to the crate's repository (see {base}/login)"
    )]
    YankInActions { base: String },

    #[error(
        "ACTIONS_ID_TOKEN_REQUEST_URL is invalid: {error}; re-run the job, and if it keeps failing see \
         https://www.githubstatus.com"
    )]
    RequestUrlInvalid { error: url::ParseError },

    #[error(
        "could not get an OIDC token from GitHub Actions: {error}; re-run the job, and if it keeps failing see \
         https://www.githubstatus.com"
    )]
    OidcUnavailable { error: reqwest::Error },

    #[error(
        "GitHub Actions returned an unexpected OIDC response: {error}; re-run the job, and if it keeps failing see \
         https://www.githubstatus.com"
    )]
    OidcResponse { error: reqwest::Error },

    #[error(
        "could not reach {base}: {error}; check the registry URL in the job's Cargo config and the runner's \
         connection, then re-run the job (see https://status.privatecrates.dev)"
    )]
    RegistryUnreachable { base: String, error: reqwest::Error },

    /// The registry's own answer: its detail says why and what to do.
    #[error("{base} refused the OIDC token ({status}): {detail} (see {base}/login#ci)")]
    Refused {
        base: String,
        status: StatusCode,
        detail: String,
    },

    #[error(
        "{base} refused the OIDC token ({status}), and the answer was not a PrivateCrates error; check that the \
         registry index URL in the job's Cargo config is this registry's (see https://status.privatecrates.dev)"
    )]
    RefusedUnexplained { base: String, status: StatusCode },

    #[error(
        "{base} returned an unexpected token response: {error}; check that the registry index URL in the job's \
         Cargo config is this registry's (see https://status.privatecrates.dev)"
    )]
    TokenResponse { base: String, error: reqwest::Error },
}

impl Failure {
    /// The registry's refusal of an OIDC token, from the answer's body when it is JSON. Only PrivateCrates' own error
    /// carries a detail; any other answer did not come from a registry.
    pub fn refusal(base: &str, status: StatusCode, body: Option<serde_json::Value>) -> Self {
        let detail = body
            .as_ref()
            .and_then(|body| body["errors"][0]["detail"].as_str())
            .filter(|detail| !detail.is_empty());
        match detail {
            Some(detail) => Self::Refused {
                base: base.to_owned(),
                status,
                detail: detail.to_owned(),
            },
            None => Self::RefusedUnexplained {
                base: base.to_owned(),
                status,
            },
        }
    }
}

/// Cargo shows the message, which holds every cause's text.
impl From<Failure> for cargo_credential::Error {
    fn from(failure: Failure) -> Self {
        Self::Other(failure.to_string().into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    privatecrates_next_steps::error_variants!(
        Failure;
        Auth,
        NoIdTokenPermission,
        OtherCi,
        NotSignedIn,
        YankInActions,
        RequestUrlInvalid,
        OidcUnavailable,
        OidcResponse,
        RegistryUnreachable,
        Refused,
        RefusedUnexplained,
        TokenResponse,
    );

    const EXEMPT: &[(&str, &str)] = &[(
        "Auth",
        "privatecrates-auth's messages, which its own test checks",
    )];

    fn examples() -> Vec<Failure> {
        let http = reqwest::blocking::Client::new();
        let reqwest_error = || http.get("not a url").build().unwrap_err();
        let base = || "https://acme.privatecrates.dev".to_owned();
        vec![
            Failure::Auth(privatecrates_auth::Error::Declined),
            Failure::NoIdTokenPermission { base: base() },
            Failure::OtherCi { base: base() },
            Failure::NotSignedIn {
                base: base(),
                login: "cargo login --registry acme".into(),
            },
            Failure::YankInActions { base: base() },
            Failure::RequestUrlInvalid {
                error: url::Url::parse("not a url").unwrap_err(),
            },
            Failure::OidcUnavailable {
                error: reqwest_error(),
            },
            Failure::OidcResponse {
                error: reqwest_error(),
            },
            Failure::RegistryUnreachable {
                base: base(),
                error: reqwest_error(),
            },
            Failure::Refused {
                base: base(),
                status: StatusCode::FORBIDDEN,
                detail: "the workflow's repository is not in the GitHub organisation".into(),
            },
            Failure::RefusedUnexplained {
                base: base(),
                status: StatusCode::NOT_FOUND,
            },
            Failure::TokenResponse {
                base: base(),
                error: reqwest_error(),
            },
        ]
    }

    #[test]
    fn a_refusal_is_explained_only_by_a_registry_error_with_a_detail() {
        let detail = |body: Option<serde_json::Value>| match Failure::refusal(
            "https://acme.privatecrates.dev",
            StatusCode::FORBIDDEN,
            body,
        ) {
            Failure::Refused { detail, .. } => Some(detail),
            Failure::RefusedUnexplained { .. } => None,
            other => panic!("not a refusal: {other}"),
        };
        let errors =
            |detail: serde_json::Value| serde_json::json!({ "errors": [{ "detail": detail }] });
        assert_eq!(
            detail(Some(errors("the workflow is not allowed".into()))),
            Some("the workflow is not allowed".to_owned())
        );
        assert_eq!(detail(Some(errors("".into()))), None);
        assert_eq!(detail(Some(errors(5.into()))), None);
        assert_eq!(
            detail(Some(serde_json::json!({ "message": "Not Found" }))),
            None
        );
        assert_eq!(detail(None), None, "a body that is not JSON");
    }

    #[test]
    fn every_failure_names_a_next_step() {
        privatecrates_next_steps::assert_next_steps(VARIANTS, variant, &examples(), EXEMPT);
    }
}
