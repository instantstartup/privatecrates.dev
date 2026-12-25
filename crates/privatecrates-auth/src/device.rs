//! Signing a developer in with GitHub's device flow for the registry's reader App (SPEC §3.1).
//!
//! The resulting user access token (`ghu_…`) can do only what the reader App may do: read repository metadata. It
//! lasts eight hours and is refreshed directly with GitHub; the refresh token never goes to the registry.

use std::time::Duration;

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};

use crate::{
    Error, now,
    store::{Store, Stored},
    trusted::{self, Trust},
};

#[derive(Deserialize)]
struct AuthInfo {
    github_client_id: String,
    github_url: String,
}

/// A usable access token for the registry: from the store, refreshed, or from a new sign-in. A registry's own
/// token comes first; failing that, the one `cargo privatecrates login` stored for the whole domain (the same
/// reader App token serves every registry under it), so a developer signs in once.
pub fn token(http: &Client, base: &str, store: &Store) -> Result<Stored, Error> {
    match stored(http, base, store)? {
        Some(stored) => Ok(stored),
        None => sign_in(http, base, store),
    }
}

/// A usable stored token for the registry, refreshed if need be, without signing in: the registry's own, or the
/// domain-wide one from `cargo privatecrates login`. `None` when the user must sign in.
pub fn stored(http: &Client, base: &str, store: &Store) -> Result<Option<Stored>, Error> {
    if let Some(stored) = current(http, base, store)? {
        return Ok(Some(stored));
    }
    match apex_of(base) {
        Some(apex) => current(http, &apex, store),
        None => Ok(None),
    }
}

/// Whether a person can see and answer a sign-in prompt: a terminal on stdin or stderr. Editors run Cargo in the
/// background with neither (rust-analyzer's `cargo metadata`, for example), where a prompt would wait unseen.
/// `PRIVATECRATES_INTERACTIVE=1` or `0` overrides the guess.
pub fn interactive() -> bool {
    use std::io::IsTerminal;
    match std::env::var("PRIVATECRATES_INTERACTIVE").as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        _ => std::io::stdin().is_terminal() || std::io::stderr().is_terminal(),
    }
}

/// The domain a registry is served under: `https://acme.privatecrates.dev` → `https://privatecrates.dev`.
pub fn apex_of(registry: &str) -> Option<String> {
    let (scheme, rest) = registry.split_once("://")?;
    let (label, apex) = rest.trim_end_matches('/').split_once('.')?;
    (!label.is_empty() && !apex.is_empty()).then(|| format!("{scheme}://{apex}"))
}

/// A usable access token from the store, refreshed with GitHub if it has expired, without signing in. `None` when
/// the user must sign in again.
pub fn current(http: &Client, base: &str, store: &Store) -> Result<Option<Stored>, Error> {
    trusted::require(base)?;
    let now = now();
    let Some(stored) = store.load(base)? else {
        return Ok(None);
    };
    if stored.expires_at > now + 60 {
        return Ok(Some(stored));
    }
    if let Some(refresh) = stored.refresh_token.as_deref()
        && stored.refresh_expires_at.is_none_or(|at| at > now)
    {
        let info = auth_info(http, base)?;
        if let Ok(Some(fresh)) = grant(
            http,
            &info,
            &[("grant_type", "refresh_token"), ("refresh_token", refresh)],
        ) {
            store.save(base, &fresh)?;
            return Ok(Some(fresh));
        }
    }
    Ok(None)
}

/// A device-flow sign-in waiting for the person to approve it on GitHub.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Started {
    pub verification_uri: String,
    pub user_code: String,
    /// Unix seconds: after this, the code no longer works.
    pub expires_at: i64,
    /// What [`finish`] polls GitHub with. Keep it private: with it, a sign-in the person approves can be finished.
    pub device_code: String,
    pub interval: u64,
}

/// Printed beside every device sign-in code: the code signs in whoever started the flow, with the access of whoever
/// approves it.
pub const ONLY_YOUR_OWN_CODE: &str = "Only enter a code that your own terminal printed just now: a code from \
                                      anyone else would sign them in with your access.";

/// Runs the device flow and stores the result.
pub fn sign_in(http: &Client, base: &str, store: &Store) -> Result<Stored, Error> {
    let started = start(http, base)?;
    eprintln!(
        "To use {base}, sign in with GitHub: open {} and enter the code {}\n{ONLY_YOUR_OWN_CODE}\nWaiting for you to \
         approve it (the code expires in {} minutes)…",
        started.verification_uri,
        started.user_code,
        (started.expires_at - now()).max(0) / 60
    );
    let stored = finish(http, base, store, &started)?;
    eprintln!("Signed in.");
    Ok(stored)
}

/// Asks GitHub for a sign-in code, without waiting for the person to approve it.
pub fn start(http: &Client, base: &str) -> Result<Started, Error> {
    #[derive(Deserialize)]
    struct DeviceCode {
        device_code: String,
        user_code: String,
        verification_uri: String,
        expires_in: u64,
        interval: u64,
    }
    let info = auth_info(http, base)?;
    let code: DeviceCode = http
        .post(format!("{}/login/device/code", info.github_url))
        .header("Accept", "application/json")
        .form(&[("client_id", info.github_client_id.as_str())])
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.json())
        .map_err(|error| Error::StartSignIn { error })?;
    Ok(Started {
        verification_uri: code.verification_uri,
        user_code: code.user_code,
        expires_at: now() + code.expires_in as i64,
        device_code: code.device_code,
        interval: code.interval,
    })
}

/// Waits until the person approves a sign-in [`start`]ed, or declines it or it expires, and stores the token.
pub fn finish(
    http: &Client,
    base: &str,
    store: &Store,
    started: &Started,
) -> Result<Stored, Error> {
    let info = auth_info(http, base)?;
    let code = started;
    let mut interval = code.interval;
    let deadline = code.expires_at;
    while now() < deadline {
        std::thread::sleep(Duration::from_secs(interval));
        match grant(
            http,
            &info,
            &[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("device_code", code.device_code.as_str()),
            ],
        ) {
            Ok(Some(stored)) => {
                store.save(base, &stored)?;
                return Ok(stored);
            }
            Ok(None) => {}
            Err(Poll::SlowDown) => interval += 5,
            Err(Poll::Failed(e)) => return Err(e),
        }
    }
    Err(Error::Expired)
}

enum Poll {
    SlowDown,
    Failed(Error),
}

impl From<Error> for Poll {
    fn from(e: Error) -> Self {
        Self::Failed(e)
    }
}

/// Asks GitHub for a token. `Ok(None)` while the user has not yet approved.
fn grant(http: &Client, info: &AuthInfo, params: &[(&str, &str)]) -> Result<Option<Stored>, Poll> {
    #[derive(Deserialize)]
    struct Response {
        access_token: Option<String>,
        expires_in: Option<i64>,
        refresh_token: Option<String>,
        refresh_token_expires_in: Option<i64>,
        error: Option<String>,
    }
    let mut form = vec![("client_id", info.github_client_id.as_str())];
    form.extend_from_slice(params);
    let response: Response = http
        .post(format!("{}/login/oauth/access_token", info.github_url))
        .header("Accept", "application/json")
        .form(&form)
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.json())
        .map_err(|error| Error::FinishSignIn { error })?;
    match (response.access_token, response.error.as_deref()) {
        (Some(access_token), _) => {
            let now = now();
            Ok(Some(Stored {
                access_token,
                // GitHub App user tokens last eight hours unless expiry is disabled.
                expires_at: now + response.expires_in.unwrap_or(8 * 60 * 60),
                refresh_token: response.refresh_token,
                refresh_expires_at: response.refresh_token_expires_in.map(|s| now + s),
            }))
        }
        (None, Some("authorization_pending")) => Ok(None),
        (None, Some("slow_down")) => Err(Poll::SlowDown),
        (None, Some("access_denied")) => Err(Poll::Failed(Error::Declined)),
        (None, Some("expired_token")) => Err(Poll::Failed(Error::Expired)),
        (None, error) => Err(Poll::Failed(Error::Refused {
            reason: error.unwrap_or("no reason given").to_owned(),
        })),
    }
}

fn auth_info(http: &Client, base: &str) -> Result<AuthInfo, Error> {
    let trust = trusted::require(base)?;
    let mut info: AuthInfo = http
        .get(format!("{base}/api/v1/auth"))
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.json())
        .map_err(|error| Error::RegistryUnreachable {
            base: base.to_owned(),
            error,
        })?;
    info.github_url = github_url(
        trust,
        info.github_url,
        std::env::var_os("PRIVATECRATES_TRUST_REGISTRY_GITHUB_URL").is_some(),
    );
    Ok(info)
}

/// Where sign-ins and refresh tokens go: GitHub itself, never wherever a registry says GitHub is, so a compromised
/// registry cannot collect them. Tests against a fake GitHub opt in to a loopback registry's answer with
/// `PRIVATECRATES_TRUST_REGISTRY_GITHUB_URL`; a served registry's answer is never taken.
fn github_url(trust: Trust, registry_answer: String, override_set: bool) -> String {
    match (trust, override_set) {
        (Trust::Loopback, true) => registry_answer,
        _ => "https://github.com".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apex_of_a_registry() {
        assert_eq!(
            apex_of("https://acme.privatecrates.dev").as_deref(),
            Some("https://privatecrates.dev")
        );
        assert_eq!(
            apex_of("https://acme.dev.privatecrates.dev/").as_deref(),
            Some("https://dev.privatecrates.dev")
        );
        assert_eq!(
            apex_of("http://acme.localhost:8080").as_deref(),
            Some("http://localhost:8080")
        );
        assert_eq!(apex_of("https://localhost"), None);
        assert_eq!(apex_of("not a url"), None);
    }

    #[test]
    fn sign_in_refuses_an_untrusted_registry_without_a_request() {
        // Every request goes to a proxy nothing listens on, so one sent fails as unreachable, not untrusted.
        let http = Client::builder()
            .proxy(reqwest::Proxy::all("http://127.0.0.1:9").unwrap())
            .build()
            .unwrap();
        let dir = std::env::temp_dir().join(format!(
            "privatecrates-auth-{}-untrusted",
            std::process::id()
        ));
        let store = Store::File(dir.join("credentials.json"));
        let base = "https://example.com";
        // A token stored for it by an earlier version is never handed out.
        let fresh = Stored {
            access_token: "token".into(),
            expires_at: now() + 3600,
            refresh_token: None,
            refresh_expires_at: None,
        };
        store.save(base, &fresh).unwrap();
        let current = current(&http, base, &store);
        assert!(
            matches!(current, Err(Error::UntrustedRegistry { .. })),
            "{current:?}"
        );
        let signed_in = sign_in(&http, base, &store);
        assert!(
            matches!(signed_in, Err(Error::UntrustedRegistry { .. })),
            "{signed_in:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_github_url_override_applies_to_loopback_only() {
        let answer = "http://localhost:9/github";
        let table = [
            (Trust::Loopback, true, answer),
            (Trust::Loopback, false, "https://github.com"),
            (Trust::Served, true, "https://github.com"),
            (Trust::Served, false, "https://github.com"),
        ];
        for (trust, override_set, expected) in table {
            assert_eq!(
                github_url(trust, answer.to_owned(), override_set),
                expected,
                "{trust:?} with the override {override_set}"
            );
        }
    }
}
