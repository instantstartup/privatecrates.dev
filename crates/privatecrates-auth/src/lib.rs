//! Signing a developer in to PrivateCrates, shared by the credential provider (`cargo-credential-privatecrates`)
//! and `cargo privatecrates` (SPEC §3.1).
//!
//! - [`device`]: GitHub's device flow for the registry's reader App, and refreshing its tokens.
//! - [`store`]: where the tokens are kept: the operating system's keyring, or a file readable only by the user.
//! - [`trusted`]: the registries the client tools answer for.

pub mod device;
pub mod store;
pub mod trusted;

use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

/// Why signing in, or reading or writing the stored tokens, failed. Each message says what happened, then what to
/// do, and holds its cause's text: so no variant has a `source()`, and a reader walking the chain (`{:#}`, Cargo's
/// "Caused by") shows each cause once. Show the message as it is.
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
        "the system keyring failed: {error}. Set PRIVATECRATES_CREDENTIAL_STORE=file to store the token in a file \
         instead"
    )]
    Keyring { error: keyring_core::Error },

    #[error("cannot find a configuration directory; set PRIVATECRATES_CONFIG_DIR")]
    NoConfigDir,

    #[error(
        "cannot read {}: {error}; check that you can read it, or set PRIVATECRATES_CONFIG_DIR to a directory of \
         your own",
        path.display()
    )]
    ReadStore {
        path: PathBuf,
        error: std::io::Error,
    },

    #[error(
        "cannot read the PrivateCrates credentials in {}: {error}; delete the file, which signs you out of every \
         registry it holds, then sign in again",
        path.display()
    )]
    ParseStore {
        path: PathBuf,
        error: serde_json::Error,
    },

    #[error(
        "cannot write {}: {error}; check that you can write to its directory, or set PRIVATECRATES_CONFIG_DIR to \
         a directory you can write to",
        path.display()
    )]
    WriteStore {
        path: PathBuf,
        error: std::io::Error,
    },

    #[error(
        "cannot serialise the PrivateCrates token: {error}; this is a bug: please report it to \
         contact@privatecrates.dev"
    )]
    Serialise { error: serde_json::Error },

    #[error(
        "could not reach {base}: {error}; check the registry URL and your connection, then try again (see \
         https://status.privatecrates.dev)"
    )]
    RegistryUnreachable { base: String, error: reqwest::Error },

    #[error(
        "could not start signing in with GitHub: {error}; check your connection to GitHub and try again (see \
         https://www.githubstatus.com)"
    )]
    StartSignIn { error: reqwest::Error },

    #[error(
        "could not sign in with GitHub: {error}; check your connection to GitHub and try again (see \
         https://www.githubstatus.com)"
    )]
    FinishSignIn { error: reqwest::Error },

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

    #[error(
        "{base} is not a PrivateCrates registry: the credential provider answers only for \
         https://<name>.privatecrates.dev (and dev.privatecrates.dev). Check the registry's index URL in \
         .cargo/config.toml"
    )]
    UntrustedRegistry { base: String },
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

    privatecrates_next_steps::error_variants!(
        Error;
        CredentialStoreSetting,
        KeyringUnavailable,
        Keyring,
        NoConfigDir,
        ReadStore,
        ParseStore,
        WriteStore,
        Serialise,
        RegistryUnreachable,
        StartSignIn,
        FinishSignIn,
        Declined,
        Expired,
        Refused,
        UntrustedRegistry,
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
                error: keyring_core::Error::NoDefaultStore,
            },
            Error::NoConfigDir,
            Error::ReadStore {
                path: path.clone(),
                error: io_error(),
            },
            Error::ParseStore {
                path: path.clone(),
                error: serde_json::from_str::<u8>("{not json").unwrap_err(),
            },
            Error::WriteStore {
                path,
                error: io_error(),
            },
            Error::Serialise {
                error: serde_json::from_str::<u8>("x").unwrap_err(),
            },
            Error::RegistryUnreachable {
                base: "https://acme.privatecrates.dev".into(),
                error: reqwest_error(),
            },
            Error::StartSignIn {
                error: reqwest_error(),
            },
            Error::FinishSignIn {
                error: reqwest_error(),
            },
            Error::Declined,
            Error::Expired,
            Error::Refused {
                reason: "incorrect_client_credentials".into(),
            },
            Error::UntrustedRegistry {
                base: "https://example.com".into(),
            },
        ]
    }

    #[test]
    fn every_auth_error_names_a_next_step() {
        privatecrates_next_steps::assert_next_steps(VARIANTS, variant, &examples(), EXEMPT);
    }
}
