//! Cargo credential provider for PrivateCrates (SPEC §3.1).
//!
//! - In GitHub Actions, it uses the job's OIDC token: exchanged for a read-only registry token to read, or bound
//!   to the exact crate, version and checksum Cargo is about to upload to publish.
//! - On a developer's machine, it signs in with GitHub's device flow for the registry's reader App, and keeps the
//!   resulting narrow token in the operating system's keyring.

mod actions;
mod failure;

use cargo_credential::{
    Action, CacheControl, Credential, CredentialResponse, Error, Operation, RegistryInfo, Secret,
};
use failure::Failure;
use privatecrates_auth::{device, store::Store, trusted};
use privatecrates_common::audience;

struct Provider;

impl Credential for Provider {
    fn perform(
        &self,
        registry: &RegistryInfo<'_>,
        action: &Action<'_>,
        _args: &[&str],
    ) -> Result<CredentialResponse, Error> {
        let base = base(registry.index_url)?;
        match action {
            Action::Get(operation) => get(&base, registry.name, operation),
            Action::Login(_) => {
                let store = Store::open().map_err(Failure::from)?;
                device::sign_in(&http(&base)?, &base, &store).map_err(Failure::from)?;
                Ok(CredentialResponse::Login)
            }
            Action::Logout => {
                Store::open()
                    .and_then(|store| store.delete(&base))
                    .map_err(Failure::from)?;
                Ok(CredentialResponse::Logout)
            }
            _ => Err(Error::OperationNotSupported),
        }
    }
}

/// The registry's base URL, refused unless PrivateCrates serves it or it is on loopback: every action, in CI or on a
/// developer's machine, starts from it, so no request goes to any other host.
fn base(index_url: &str) -> Result<String, Error> {
    let base = audience::base_url_from_index(index_url).ok_or(Error::UrlNotSupported)?;
    trusted::require(&base).map_err(Failure::from)?;
    Ok(base)
}

fn get(
    base: &str,
    registry: Option<&str>,
    operation: &Operation<'_>,
) -> Result<CredentialResponse, Error> {
    if let Some(job) = actions::Job::from_env() {
        return job.get(base, operation);
    }
    if std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true") {
        return Err(Failure::NoIdTokenPermission {
            base: base.to_owned(),
        }
        .into());
    }
    if std::env::var_os("CI").is_some() {
        return Err(Failure::OtherCi {
            base: base.to_owned(),
        }
        .into());
    }
    let store = Store::open().map_err(Failure::from)?;
    let http = http(base)?;
    let token = match device::stored(&http, base, &store).map_err(Failure::from)? {
        Some(token) => token,
        None if device::interactive() => {
            device::sign_in(&http, base, &store).map_err(Failure::from)?
        }
        // Fail at once rather than wait for an approval nobody can see.
        None => {
            let login = match registry {
                Some(name) => format!("cargo login --registry {name}"),
                None => "cargo login".to_owned(),
            };
            return Err(Failure::NotSignedIn {
                base: base.to_owned(),
                login,
            }
            .into());
        }
    };
    Ok(CredentialResponse::Get {
        token: Secret::from(token.access_token),
        cache: expires(token.expires_at),
        operation_independent: true,
    })
}

/// Cache a token for this Cargo invocation until a minute before it expires.
fn expires(at: i64) -> CacheControl {
    match time::OffsetDateTime::from_unix_timestamp(at - 60) {
        Ok(expiration) => CacheControl::Expires { expiration },
        Err(_) => CacheControl::Never,
    }
}

/// The provider's HTTP client for the registry at `base`.
fn http(base: &str) -> Result<reqwest::blocking::Client, Error> {
    let builder = reqwest::blocking::Client::builder()
        .user_agent(concat!(
            "cargo-credential-privatecrates/",
            env!("CARGO_PKG_VERSION")
        ))
        .timeout(std::time::Duration::from_secs(30));
    trusted::pin_loopback(builder, base)
        .build()
        .map_err(|e| Error::Other(Box::new(e)))
}

fn main() {
    cargo_credential::main(Provider);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_action_starts_from_a_trusted_registry() {
        for untrusted in [
            "sparse+https://example.com/index/",
            "sparse+http://acme.privatecrates.dev/index/",
        ] {
            let refused = base(untrusted);
            assert!(
                matches!(refused, Err(Error::Other(_))),
                "{untrusted}: {refused:?}"
            );
        }
        assert_eq!(
            base("sparse+https://acme.privatecrates.dev/index/").unwrap(),
            "https://acme.privatecrates.dev"
        );
        assert_eq!(
            base("sparse+http://acme.localhost:8080/index/").unwrap(),
            "http://acme.localhost:8080"
        );
    }
}
