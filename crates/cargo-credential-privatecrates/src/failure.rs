//! Why the credential provider failed, each message saying what happened and then what to do. Cargo shows the
//! message as the error.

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
        "ACTIONS_ID_TOKEN_REQUEST_URL is invalid: {source}; re-run the job, and if it keeps failing see \
         https://www.githubstatus.com"
    )]
    RequestUrlInvalid {
        #[source]
        source: url::ParseError,
    },

    #[error(
        "could not get an OIDC token from GitHub Actions: {source}; re-run the job, and if it keeps failing see \
         https://www.githubstatus.com"
    )]
    OidcUnavailable {
        #[source]
        source: reqwest::Error,
    },

    #[error(
        "GitHub Actions returned an unexpected OIDC response: {source}; re-run the job, and if it keeps failing see \
         https://www.githubstatus.com"
    )]
    OidcResponse {
        #[source]
        source: reqwest::Error,
    },

    #[error(
        "could not reach {base}: {source}; check the registry URL in the job's Cargo config and the runner's \
         connection, then re-run the job (see https://status.privatecrates.dev)"
    )]
    RegistryUnreachable {
        base: String,
        #[source]
        source: reqwest::Error,
    },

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
        "{base} returned an unexpected token response: {source}; check that the registry index URL in the job's \
         Cargo config is this registry's (see https://status.privatecrates.dev)"
    )]
    TokenResponse {
        base: String,
        #[source]
        source: reqwest::Error,
    },
}

/// Cargo prints a boxed error's sources under "Caused by", and each message here already holds its source's text, so
/// Cargo gets the message alone.
impl From<Failure> for cargo_credential::Error {
    fn from(failure: Failure) -> Self {
        Self::Other(failure.to_string().into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    privatecrates_testkit::error_variants!(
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
                source: url::Url::parse("not a url").unwrap_err(),
            },
            Failure::OidcUnavailable {
                source: reqwest_error(),
            },
            Failure::OidcResponse {
                source: reqwest_error(),
            },
            Failure::RegistryUnreachable {
                base: base(),
                source: reqwest_error(),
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
                source: reqwest_error(),
            },
        ]
    }

    #[test]
    fn every_failure_names_a_next_step() {
        let examples: Vec<_> = examples()
            .iter()
            .map(|e| (variant(e), e.to_string()))
            .collect();
        privatecrates_testkit::assert_next_steps(VARIANTS, &examples, EXEMPT);
    }
}
