//! Google Cloud KMS, which signs and decrypts with keys the server never holds: a service account's access token from
//! Google's OAuth token endpoint, then `asymmetricSign` on a SHA-256 digest or `decrypt` on a ciphertext. REST calls,
//! made over the server's own HTTP client.

use std::sync::Arc;

use apollo_errors::Error;
use base64::Engine;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use miette::Diagnostic;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use url::Url;

use crate::http_error::HttpError;

/// What the access token lets its holder do: use Cloud KMS keys, as far as the service account's roles allow.
const SCOPE: &str = "https://www.googleapis.com/auth/cloudkms";
/// How long an assertion for the token endpoint is good for: Google takes at most an hour.
const ASSERTION_SECS: u64 = 3600;
/// An access token is replaced this long before it expires, so none is sent as it lapses.
const TOKEN_MARGIN_SECS: u64 = 5 * 60;
/// The longest an access token from Google lasts.
const TOKEN_MAX_SECS: u64 = 3600;

/// The words of a key version's name, a key's being the first four.
const NAME_WORDS: [&str; 5] = [
    "projects",
    "locations",
    "keyRings",
    "cryptoKeys",
    "cryptoKeyVersions",
];

/// Whether `name` is `words` each followed by a value, all joined by `/`, each value letters, digits, `-` or `_`:
/// so the name is a URL path as it stands.
fn has_shape(name: &str, words: &[&str]) -> bool {
    let segments: Vec<&str> = name.split('/').collect();
    segments.len() == 2 * words.len()
        && segments.chunks(2).zip(words).all(|(pair, word)| {
            pair[0] == *word
                && !pair[1].is_empty()
                && pair[1]
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

/// A Cloud KMS key version's full name, `projects/P/locations/L/keyRings/R/cryptoKeys/K/cryptoKeyVersions/N`, its
/// shape checked: what signs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KmsKeyVersion(String);

impl KmsKeyVersion {
    pub const SHAPE: &str = "projects/…/locations/…/keyRings/…/cryptoKeys/…/cryptoKeyVersions/N";

    /// The name, if it has [`Self::SHAPE`].
    pub fn parse(name: &str) -> Option<Self> {
        has_shape(name, &NAME_WORDS).then(|| Self(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A Cloud KMS key's full name, `projects/P/locations/L/keyRings/R/cryptoKeys/K`, its shape checked: what decrypts,
/// with whichever of its versions encrypted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KmsKey(String);

impl KmsKey {
    pub const SHAPE: &str = "projects/…/locations/…/keyRings/…/cryptoKeys/…";

    /// The name, if it has [`Self::SHAPE`].
    pub fn parse(name: &str) -> Option<Self> {
        has_shape(name, &NAME_WORDS[..4]).then(|| Self(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A service account's JSON key, the parts of it that get an access token. No `Debug`: it holds the private key.
#[derive(Clone)]
pub struct KmsCredentials {
    client_email: String,
    key: EncodingKey,
    token_uri: Url,
}

impl KmsCredentials {
    /// Reads a service account's JSON key, as Google's console downloads it. The error is a reason that never
    /// quotes the value.
    pub fn parse(json: &str) -> Result<Self, &'static str> {
        #[derive(Deserialize)]
        struct Key {
            client_email: String,
            private_key: String,
            token_uri: String,
        }
        let key: Key = serde_json::from_str(json).map_err(|_| {
            "expected a Google service account's JSON key, with client_email, private_key and token_uri"
        })?;
        Ok(Self {
            client_email: key.client_email,
            key: EncodingKey::from_rsa_pem(key.private_key.as_bytes())
                .map_err(|_| "its private_key is not a PEM-encoded RSA key")?,
            token_uri: key
                .token_uri
                .parse()
                .map_err(|_| "its token_uri is not a URL")?,
        })
    }
}

/// A call to Google failed. Never holds a token, an assertion or a key, nor anything of an answer's body.
#[derive(Debug, Clone, Error, Diagnostic)]
pub enum KmsError {
    #[error("Google's token endpoint answered {status}")]
    #[diagnostic(code(kms::token))]
    Token { status: StatusCode },
    #[error("Cloud KMS answered {status} to a signing request")]
    #[diagnostic(code(kms::sign))]
    Sign { status: StatusCode },
    #[error("Cloud KMS answered {status} to a decrypt request")]
    #[diagnostic(code(kms::decrypt))]
    Decrypt { status: StatusCode },
    #[error("Cloud KMS answered {status} to a request for a key's public half")]
    #[diagnostic(code(kms::public_key))]
    PublicKey { status: StatusCode },
    #[error("a request to Google failed")]
    #[diagnostic(code(kms::http))]
    Http {
        #[source]
        source: Arc<HttpError>,
    },
    #[error("unexpected answer from Google: {reason}")]
    #[diagnostic(code(kms::malformed))]
    Malformed { reason: &'static str },
    #[error("could not sign the assertion for Google's token endpoint")]
    #[diagnostic(code(kms::assertion))]
    Assertion {
        #[source]
        source: Arc<jsonwebtoken::errors::Error>,
    },
}

impl KmsError {
    /// Google itself is failing: it could not be reached, or answered 5xx. Nothing about the request was wrong, so
    /// it can be tried again later.
    pub fn is_unavailable(&self) -> bool {
        match self {
            Self::Token { status }
            | Self::Sign { status }
            | Self::Decrypt { status }
            | Self::PublicKey { status } => status.is_server_error(),
            Self::Http { source } => source.is_unreachable(),
            Self::Malformed { .. } | Self::Assertion { .. } => false,
        }
    }
}

impl From<reqwest::Error> for KmsError {
    fn from(source: reqwest::Error) -> Self {
        Self::Http {
            source: Arc::new(source.into()),
        }
    }
}

/// The part of a JWT that is signed, `{header}.{claims}`, each JSON base64url-encoded: the serialization
/// `jsonwebtoken::encode` signs, so a key in KMS and a local key sign one set of claims alike.
pub fn jwt_signing_input(
    header: &Header,
    claims: &impl Serialize,
) -> Result<String, jsonwebtoken::errors::Error> {
    let segment = |json: Vec<u8>| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json);
    Ok(format!(
        "{}.{}",
        segment(serde_json::to_vec(header)?),
        segment(serde_json::to_vec(claims)?)
    ))
}

/// A key version's public half, as Cloud KMS gives it.
#[derive(Debug, Deserialize)]
pub struct PublicKey {
    /// KMS's name for the key's algorithm, such as `EC_SIGN_P256_SHA256`.
    pub algorithm: String,
    /// The public key, a PEM-encoded SubjectPublicKeyInfo.
    pub pem: String,
}

/// Signs and decrypts with Cloud KMS keys as one service account.
pub struct Kms {
    http: reqwest::Client,
    /// `https://cloudkms.googleapis.com`.
    api: Url,
    credentials: KmsCredentials,
    /// The access token and when it expires (Unix seconds), reused while [`token_reusable`]. Held across a
    /// refresh, so concurrent signers make one token request.
    token: tokio::sync::Mutex<Option<(String, u64)>>,
}

impl Kms {
    /// `http` carries the deadline of every call.
    pub fn new(http: reqwest::Client, api: Url, credentials: KmsCredentials) -> Self {
        Self {
            http,
            api,
            credentials,
            token: tokio::sync::Mutex::new(None),
        }
    }

    /// Signs a SHA-256 digest with `key`: the signature as KMS gives it, which is PKCS #1 v1.5 for an RSA key and a
    /// DER-encoded ECDSA signature for an EC P-256 key. `now` is Unix seconds.
    pub async fn asymmetric_sign(
        &self,
        key: &KmsKeyVersion,
        sha256: [u8; 32],
        now: u64,
    ) -> Result<Vec<u8>, KmsError> {
        #[derive(Deserialize)]
        struct Signed {
            signature: String,
        }
        let base64 = base64::engine::general_purpose::STANDARD;
        let signed: Signed = self
            .call(
                &format!("{}:asymmetricSign", key.as_str()),
                serde_json::json!({ "digest": { "sha256": base64.encode(sha256) } }),
                now,
                |status| KmsError::Sign { status },
                "the signing answer has no signature",
            )
            .await?;
        base64
            .decode(signed.signature)
            .map_err(|_| KmsError::Malformed {
                reason: "the signature is not base64",
            })
    }

    /// Decrypts `ciphertext`, which `key` encrypted: the plaintext as KMS gives it. `now` is Unix seconds.
    pub async fn decrypt(
        &self,
        key: &KmsKey,
        ciphertext: &[u8],
        now: u64,
    ) -> Result<Vec<u8>, KmsError> {
        #[derive(Deserialize)]
        struct Decrypted {
            plaintext: String,
        }
        let base64 = base64::engine::general_purpose::STANDARD;
        let decrypted: Decrypted = self
            .call(
                &format!("{}:decrypt", key.as_str()),
                serde_json::json!({ "ciphertext": base64.encode(ciphertext) }),
                now,
                |status| KmsError::Decrypt { status },
                "the decrypt answer has no plaintext",
            )
            .await?;
        base64
            .decode(decrypted.plaintext)
            .map_err(|_| KmsError::Malformed {
                reason: "the plaintext is not base64",
            })
    }

    /// The public half of `key` and its algorithm. `now` is Unix seconds.
    pub async fn get_public_key(
        &self,
        key: &KmsKeyVersion,
        now: u64,
    ) -> Result<PublicKey, KmsError> {
        let url = self.url(&format!("{}/publicKey", key.as_str()));
        self.send(
            self.http.get(url),
            now,
            |status| KmsError::PublicKey { status },
            "the public key answer has no pem or algorithm",
        )
        .await
    }

    /// POSTs `body` to `v1/{method}`, as [`Self::send`] sends.
    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        body: serde_json::Value,
        now: u64,
        refused: fn(StatusCode) -> KmsError,
        reason: &'static str,
    ) -> Result<T, KmsError> {
        let request = self.http.post(self.url(method)).json(&body);
        self.send(request, now, refused, reason).await
    }

    fn url(&self, method: &str) -> Url {
        self.api
            .join(&format!("v1/{method}"))
            .expect("a checked key name is a URL path")
    }

    /// Sends `request` with an access token: the answer read as `T`, `refused` the error for a status other than
    /// success and `reason` for an answer that is not a `T`.
    async fn send<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        now: u64,
        refused: fn(StatusCode) -> KmsError,
        reason: &'static str,
    ) -> Result<T, KmsError> {
        let token = self.access_token(now).await?;
        let response = request.bearer_auth(token).send().await?;
        let status = response.status();
        if !status.is_success() {
            return Err(refused(status));
        }
        answer(response, reason).await
    }

    /// An access token with more than [`TOKEN_MARGIN_SECS`] left, from the token endpoint when the last has less.
    async fn access_token(&self, now: u64) -> Result<String, KmsError> {
        #[derive(Serialize)]
        struct Assertion<'a> {
            iss: &'a str,
            scope: &'a str,
            aud: &'a str,
            iat: u64,
            exp: u64,
        }
        #[derive(Deserialize)]
        struct Token {
            access_token: String,
            expires_in: u64,
        }
        let mut cached = self.token.lock().await;
        if let Some((token, expires_at)) = cached.as_ref()
            && token_reusable(*expires_at, now)
        {
            return Ok(token.clone());
        }
        let credentials = &self.credentials;
        let assertion = jsonwebtoken::encode(
            &Header::new(Algorithm::RS256),
            &Assertion {
                iss: &credentials.client_email,
                scope: SCOPE,
                aud: credentials.token_uri.as_str(),
                iat: now,
                exp: now + ASSERTION_SECS,
            },
            &credentials.key,
        )
        .map_err(|e| KmsError::Assertion {
            source: Arc::new(e),
        })?;
        let response = self
            .http
            .post(credentials.token_uri.clone())
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", &assertion),
            ])
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(KmsError::Token { status });
        }
        let token: Token = answer(
            response,
            "the token answer has no access_token or expires_in",
        )
        .await?;
        *cached = Some((
            token.access_token.clone(),
            token_expires_at(now, token.expires_in),
        ));
        Ok(token.access_token)
    }
}

/// Reads a JSON answer; `reason` says what it lacked, as serde's own message could quote the body.
async fn answer<T: DeserializeOwned>(
    response: reqwest::Response,
    reason: &'static str,
) -> Result<T, KmsError> {
    let body = response.bytes().await?;
    serde_json::from_slice(&body).map_err(|_| KmsError::Malformed { reason })
}

/// When a token Google says lasts `expires_in` seconds expires: never past the hour Google grants at most, so no
/// answer keeps a token longer, nor overflows.
fn token_expires_at(now: u64, expires_in: u64) -> u64 {
    now + expires_in.min(TOKEN_MAX_SECS)
}

/// Whether an access token expiring at `expires_at` is still sent at `now` (Unix seconds).
fn token_reusable(expires_at: u64, now: u64) -> bool {
    expires_at > now + TOKEN_MARGIN_SECS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_reusable_until_five_minutes_before_expiry() {
        let now = 1_800_000_000;
        for (expires_at, reusable) in [
            (now + 3600, true),
            (now + 301, true),
            (now + 300, false),
            (now, false),
            (now - 10, false),
        ] {
            assert_eq!(
                token_reusable(expires_at, now),
                reusable,
                "{}",
                expires_at as i64 - now as i64
            );
        }
    }

    #[test]
    fn a_token_lasts_at_most_an_hour() {
        let now = 1_800_000_000;
        for (expires_in, expires_at) in [
            (0, now),
            (3599, now + 3599),
            (3600, now + 3600),
            (3601, now + 3600),
            (u64::MAX, now + 3600),
        ] {
            assert_eq!(
                token_expires_at(now, expires_in),
                expires_at,
                "{expires_in}"
            );
        }
    }

    #[test]
    fn key_names_have_their_shape() {
        let version = "projects/p-1/locations/europe-west1/keyRings/apps/cryptoKeys/reader_app/cryptoKeyVersions/3";
        let key = "projects/p-1/locations/europe-west1/keyRings/session/cryptoKeys/session_key";
        assert_eq!(KmsKeyVersion::parse(version).unwrap().as_str(), version);
        assert_eq!(KmsKey::parse(key).unwrap().as_str(), key);
        assert_eq!(KmsKeyVersion::parse(key), None, "a key is not a version");
        assert_eq!(KmsKey::parse(version), None, "a version is not a key");
        for broken in [
            "",
            "projects/p/locations/l/keyRings/r",
            "projects/p/locations/l/keyRings/r/cryptoKeys",
            "projects/p/locations/l/keyRings/r/cryptoKey/k",
            "projects/p/locations/l/keyRings//cryptoKeys/k",
            "projects/p/locations/l/keyRings/r/cryptoKeys/k/",
            "projects/p/locations/l/keyRings/r/cryptoKeys/k:decrypt",
            "projects/p/locations/l/keyRings/r/cryptoKeys/..",
        ] {
            assert_eq!(KmsKey::parse(broken), None, "{broken}");
        }
        for broken in [
            "",
            // a segment missing
            "projects/p/locations/l/keyRings/r/cryptoKeys/k",
            "projects/p/locations/l/keyRings/r/cryptoKeys/k/cryptoKeyVersions",
            // a wrong word
            "projects/p/locations/l/keyRings/r/cryptoKey/k/cryptoKeyVersions/1",
            "project/p/locations/l/keyRings/r/cryptoKeys/k/cryptoKeyVersions/1",
            // an empty value
            "projects//locations/l/keyRings/r/cryptoKeys/k/cryptoKeyVersions/1",
            // a trailing or leading slash
            "projects/p/locations/l/keyRings/r/cryptoKeys/k/cryptoKeyVersions/1/",
            "/projects/p/locations/l/keyRings/r/cryptoKeys/k/cryptoKeyVersions/1",
            // a value that would change the URL
            "projects/p/locations/l/keyRings/r/cryptoKeys/k/cryptoKeyVersions/1:x",
            "projects/../locations/l/keyRings/r/cryptoKeys/k/cryptoKeyVersions/1",
            "projects/p/locations/l/keyRings/r/cryptoKeys/k/cryptoKeyVersions/1?a",
        ] {
            assert_eq!(KmsKeyVersion::parse(broken), None, "{broken}");
        }
    }

    #[test]
    fn credentials_refusals_never_quote_the_value() {
        let secret = "sentinel-secret";
        for json in [
            secret.to_owned(),
            format!(r#"{{"client_email": "{secret}", "token_uri": "https://x"}}"#),
            format!(
                r#"{{"client_email": "a", "private_key": "{secret}", "token_uri": "https://x"}}"#
            ),
            format!(r#"{{"client_email": 1, "private_key": "{secret}", "token_uri": "x"}}"#),
        ] {
            let reason = KmsCredentials::parse(&json).err().expect("refused");
            assert!(!reason.contains(secret), "{reason}");
        }
    }
}
