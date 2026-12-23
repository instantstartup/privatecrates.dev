//! Signing a developer in to PrivateCrates, shared by the credential provider (`cargo-credential-privatecrates`)
//! and `cargo privatecrates` (SPEC §3.1).
//!
//! - [`device`]: GitHub's device flow for the registry's reader App, and refreshing its tokens.
//! - [`store`]: where the tokens are kept: the operating system's keyring, or a file readable only by the user.

pub mod device;
pub mod store;

use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

/// Why signing in, or reading or writing the stored tokens, failed. Each message says what happened, then what to
/// do; it holds its source's text, since Cargo and `cargo privatecrates` show the message alone.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("PRIVATECRATES_CREDENTIAL_STORE is `{value}`; set it to `keyring` or `file`")]
    CredentialStoreSetting { value: String },

    #[error(
        "the system keyring is not available: {reason}. Set PRIVATECRATES_CREDENTIAL_STORE=file to store the token \
         in a file instead"
    )]
    KeyringUnavailable { reason: String },

    #[error(
        "the system keyring failed: {source}. Set PRIVATECRATES_CREDENTIAL_STORE=file to store the token in a file \
         instead"
    )]
    Keyring {
        #[source]
        source: keyring_core::Error,
    },

    #[error("cannot find a configuration directory; set PRIVATECRATES_CONFIG_DIR")]
    NoConfigDir,

    #[error(
        "cannot read {}: {source}; check that you can read it, or set PRIVATECRATES_CONFIG_DIR to a directory of \
         your own",
        path.display()
    )]
    ReadStore {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "cannot write {}: {source}; check that you can write to its directory, or set PRIVATECRATES_CONFIG_DIR to \
         a directory you can write to",
        path.display()
    )]
    WriteStore {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "cannot serialise the PrivateCrates token: {source}; this is a bug: please report it to \
         contact@privatecrates.dev"
    )]
    Serialise {
        #[source]
        source: serde_json::Error,
    },

    #[error(
        "could not reach {base}: {source}; check the registry URL and your connection, then try again (see \
         https://status.privatecrates.dev)"
    )]
    RegistryUnreachable {
        base: String,
        #[source]
        source: reqwest::Error,
    },

    #[error(
        "could not start signing in with GitHub: {source}; check your connection to GitHub and try again (see \
         https://www.githubstatus.com)"
    )]
    StartSignIn {
        #[source]
        source: reqwest::Error,
    },

    #[error(
        "could not sign in with GitHub: {source}; check your connection to GitHub and try again (see \
         https://www.githubstatus.com)"
    )]
    FinishSignIn {
        #[source]
        source: reqwest::Error,
    },

    #[error(
        "the GitHub sign-in was declined; run the command again and approve the code on GitHub's page"
    )]
    Declined,

    #[error("the GitHub sign-in code expired; run the command again")]
    Expired,

    #[error(
        "GitHub refused the sign-in: {reason}; run the command again, and if it keeps failing see \
         https://www.githubstatus.com"
    )]
    Refused { reason: String },
}

/// Seconds since the Unix epoch.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::Error;

    privatecrates_testkit::error_variants!(
        Error;
        CredentialStoreSetting,
        KeyringUnavailable,
        Keyring,
        NoConfigDir,
        ReadStore,
        WriteStore,
        Serialise,
        RegistryUnreachable,
        StartSignIn,
        FinishSignIn,
        Declined,
        Expired,
        Refused,
    );

    const EXEMPT: &[(&str, &str)] = &[];

    fn examples() -> Vec<Error> {
        let http = reqwest::blocking::Client::new();
        let reqwest_error = || http.get("not a url").build().unwrap_err();
        let io_error = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let path = PathBuf::from("/home/me/.config/privatecrates/credentials.json");
        vec![
            Error::CredentialStoreSetting {
                value: "vault".into(),
            },
            Error::KeyringUnavailable {
                reason: "no secret service".into(),
            },
            Error::Keyring {
                source: keyring_core::Error::NoDefaultStore,
            },
            Error::NoConfigDir,
            Error::ReadStore {
                path: path.clone(),
                source: io_error(),
            },
            Error::WriteStore {
                path,
                source: io_error(),
            },
            Error::Serialise {
                source: serde_json::from_str::<u8>("x").unwrap_err(),
            },
            Error::RegistryUnreachable {
                base: "https://acme.privatecrates.dev".into(),
                source: reqwest_error(),
            },
            Error::StartSignIn {
                source: reqwest_error(),
            },
            Error::FinishSignIn {
                source: reqwest_error(),
            },
            Error::Declined,
            Error::Expired,
            Error::Refused {
                reason: "incorrect_client_credentials".into(),
            },
        ]
    }

    #[test]
    fn every_auth_error_names_a_next_step() {
        let examples: Vec<_> = examples()
            .iter()
            .map(|e| (variant(e), e.to_string()))
            .collect();
        privatecrates_testkit::assert_next_steps(VARIANTS, &examples, EXEMPT);
    }
}
